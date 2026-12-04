#!/usr/bin/env python3
"""Build the OpenClaw Voice avatar packs: characters and backgrounds are separate, swappable layers.

Character "lavender"
  Input: art/voice-avatar/lavender/ holds pixel-aligned variants of one painting (same size, framing, pose):
  main.png, eyes-half.png, sleep.png, smile.png, mouth-a.png, mouth-o.png. The character is cut out of
  main.png with rembg's anime matting model (isnet-anime); the matte is cached as matte.png so later
  builds need neither rembg nor the network.
  Output: www/avatar/characters/lavender/character.webp (cut-out, transparent background) plus feathered
  eye/mouth patches. Patch rectangles must match CHARACTERS.lavender.patches in widgets/voice-avatar.js.

Backgrounds
  sakura:   the painting's own backdrop with the character painted out, widened to 3348x2000 so it can
            cover any card shape.
  twilight: a generated night bokeh in the same palette.
  (plain is CSS-only and needs no asset.)

Requires Pillow, NumPy and SciPy (+ rembg only when matte.png is missing):
    python3 -m pip install pillow numpy scipy "rembg[cpu]"
Usage:  python3 scripts/build-voice-avatar.py [--preview DIR]
"""
import argparse
from pathlib import Path

import numpy as np
from PIL import Image, ImageFilter
from scipy import ndimage

ROOT = Path(__file__).resolve().parent.parent
ART = ROOT / "art/voice-avatar/lavender"
WWW = ROOT / "crates/hyperdeck-server/assets/www/avatar"

EYES = (280, 545, 870, 815)  # x0, y0, x1, y1 in painting pixels
MOUTH = (405, 845, 740, 1045)
PATCHES = [
    ("eyes-half.png", EYES, "eyes-half", 60),
    ("sleep.png", EYES, "eyes-closed", 60),
    ("smile.png", EYES, "eyes-smile", 60),
    ("smile.png", MOUTH, "mouth-smile", 46),
    ("mouth-a.png", MOUTH, "mouth-a", 46),
    ("mouth-o.png", MOUTH, "mouth-o", 46),
]
WIDE = (3348, 2000)


def feather_mask(w: int, h: int, edge: float) -> Image.Image:
    """Opaque core with a soft superellipse rim, so patches blend into the base without seams."""
    yy, xx = np.mgrid[0:h, 0:w]
    cx, cy = (w - 1) / 2, (h - 1) / 2
    d = ((np.abs(xx - cx) / cx) ** 4 + (np.abs(yy - cy) / cy) ** 4) ** 0.25
    a = np.clip((1 - d) / (edge / min(cx, cy)), 0, 1)
    a = a * a * (3 - 2 * a)
    return Image.fromarray((a * 255).astype(np.uint8)).filter(ImageFilter.GaussianBlur(edge / 4))


def character_matte(main: Image.Image) -> np.ndarray:
    """Alpha (0..1) for the character: rembg isnet-anime, cached, cleaned of stray specks."""
    cache = ART / "matte.png"
    if not cache.exists():
        from rembg import new_session, remove  # optional: only needed to (re)create the matte

        cut = remove(main, session=new_session("isnet-anime"))
        cut.getchannel("A").save(cache)
    a = np.asarray(Image.open(cache).convert("L")).astype(np.float32) / 255
    h, w = a.shape
    labels, n = ndimage.label(a > 0.05)
    if n > 1:
        sizes = ndimage.sum(np.ones_like(a), labels, range(1, n + 1))
        a[labels != (1 + int(np.argmax(sizes)))] = 0  # keep only the character, drop loose petals/specks
    # The painting crops her shoulders at its left/right/bottom borders; dissolve those cuts so she
    # sits naturally on any background (this also fades out the generator's corner watermark).
    def ramp(n: int, length: int) -> np.ndarray:
        r = np.clip(np.arange(n) / length, 0, 1)
        return r * r * (3 - 2 * r)
    side = np.minimum(ramp(w, 170), ramp(w, 170)[::-1])
    bottom = ramp(h, 330)[::-1]
    return a * side[None, :] * bottom[:, None]


def bokeh(rng, h: int, w: int, count: int, rmin: float, rmax: float, amin: float, amax: float) -> np.ndarray:
    yy, xx = np.mgrid[0:h, 0:w]
    layer = np.zeros((h, w), np.float32)
    for _ in range(count):
        cx, cy, r = rng.uniform(0, w), rng.uniform(0, h), rng.uniform(rmin, rmax)
        layer = np.maximum(layer, rng.uniform(amin, amax) * np.clip(1 - np.hypot(xx - cx, yy - cy) / r, 0, 1) ** 1.6)
    return layer


def sakura_background(main: Image.Image, alpha: np.ndarray, seed: int = 7) -> Image.Image:
    """The painting's backdrop with the character filled in from its surroundings, then widened."""
    img = np.asarray(main).astype(np.float32)
    h, w, _ = img.shape
    hole = ndimage.binary_dilation(alpha > 0.04, iterations=28)
    keep = (~hole).astype(np.float32)
    # Normalised convolution at falling scales: big sigmas fill the hole, small ones restore detail.
    fill = np.zeros_like(img)
    for sigma in (220, 90, 36):
        num = np.stack([ndimage.gaussian_filter(img[..., c] * keep, sigma) for c in range(3)], -1)
        den = ndimage.gaussian_filter(keep, sigma)[..., None] + 1e-6
        est = num / den
        fill = est if sigma == 220 else np.where(den > 0.25, est, fill)
    rng = np.random.default_rng(seed)
    glow = bokeh(rng, h, w, 40, 30, 130, 0.12, 0.42)[..., None]
    fill = fill * (1 - glow) + np.array([255, 236, 246], np.float32) * glow
    soft = ndimage.gaussian_filter(hole.astype(np.float32), 18)[..., None]
    bg = img * (1 - soft) + fill * soft
    return widen(Image.fromarray(np.clip(bg, 0, 255).astype(np.uint8)), seed)


def widen(base: Image.Image, seed: int) -> Image.Image:
    """Centre the image on a 3348-wide canvas; the sides continue its edge colours with soft bokeh."""
    w, h = base.size
    pad = (WIDE[0] - w) // 2
    arr = np.asarray(base).astype(np.float32)
    rng = np.random.default_rng(seed + 1)

    def side_fill(cols: np.ndarray) -> np.ndarray:
        prof = ndimage.gaussian_filter1d(cols.mean(axis=1), 110, axis=0, mode="nearest")
        t = np.linspace(0, 1, pad)[None, :, None]
        return np.repeat(prof[:, None, :], pad, axis=1) * (1 - 0.18 * t) + np.array([246, 214, 236], np.float32) * (0.18 * t)

    canvas = np.concatenate([side_fill(arr[:, :48])[:, ::-1], arr, side_fill(arr[:, -48:])], axis=1)
    for x0 in (0, pad + w):
        layer = bokeh(rng, h, pad, 34, 40, 170, 0.18, 0.5)[..., None]
        canvas[:, x0:x0 + pad] = canvas[:, x0:x0 + pad] * (1 - layer) + np.array([255, 236, 246], np.float32) * layer
    out = Image.fromarray(np.clip(canvas, 0, 255).astype(np.uint8)).filter(ImageFilter.GaussianBlur(14))
    fade = 260
    ramp = np.ones(w, dtype=np.float32)
    ramp[:fade], ramp[-fade:] = np.linspace(0, 1, fade), np.linspace(1, 0, fade)
    ramp = ramp * ramp * (3 - 2 * ramp)
    out.paste(base, (pad, 0), Image.fromarray((np.tile(ramp, (h, 1)) * 255).astype(np.uint8)))
    return out


def twilight_background(seed: int = 11) -> Image.Image:
    """Indigo-to-violet night sky with lavender bokeh, matching the character's palette."""
    W, H = WIDE
    t = np.linspace(0, 1, H)[:, None, None]
    top, bottom = np.array([24, 20, 58], np.float32), np.array([96, 62, 128], np.float32)
    sky = np.repeat(top * (1 - t) + bottom * t, W, axis=1)
    rng = np.random.default_rng(seed)
    for color, n, rmin, rmax, amin, amax in (([196, 170, 255], 46, 40, 160, 0.10, 0.34), ([255, 214, 236], 30, 20, 80, 0.12, 0.4)):
        layer = bokeh(rng, H, W, n, rmin, rmax, amin, amax)[..., None]
        sky = sky * (1 - layer) + np.array(color, np.float32) * layer
    stars = (rng.random((H, W)) > 0.99975).astype(np.float32)
    stars = ndimage.gaussian_filter(stars, 1.6) * 9
    sky = sky + np.clip(stars, 0, 1)[..., None] * 200
    return Image.fromarray(np.clip(sky, 0, 255).astype(np.uint8)).filter(ImageFilter.GaussianBlur(3))


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--preview", type=Path, help="also write preview composites into this directory")
    args = ap.parse_args()

    main_img = Image.open(ART / "main.png").convert("RGB")
    alpha = character_matte(main_img)

    char_dir = WWW / "characters/lavender"
    char_dir.mkdir(parents=True, exist_ok=True)
    character = main_img.copy()
    character.putalpha(Image.fromarray((alpha * 255).astype(np.uint8)))
    character.save(char_dir / "character.webp", "WEBP", quality=88, method=6)
    for src_name, rect, out_name, edge in PATCHES:
        variant = Image.open(ART / src_name).convert("RGB")
        if variant.size != main_img.size:
            raise SystemExit(f"{src_name} is {variant.size}, expected {main_img.size}: variants must be pixel-aligned")
        patch = variant.crop(rect)
        # Feathered rim, and never wider than the character itself.
        rim = np.asarray(feather_mask(patch.width, patch.height, edge)).astype(np.float32) / 255
        inside = alpha[rect[1]:rect[3], rect[0]:rect[2]]
        patch.putalpha(Image.fromarray((rim * inside * 255).astype(np.uint8)))
        patch.save(char_dir / f"{out_name}.webp", "WEBP", quality=90, method=6)

    backgrounds = {"sakura": sakura_background(main_img, alpha), "twilight": twilight_background()}
    for name, img in backgrounds.items():
        d = WWW / "backgrounds" / name
        d.mkdir(parents=True, exist_ok=True)
        img.save(d / "background.webp", "WEBP", quality=80, method=6)

    if args.preview:
        args.preview.mkdir(parents=True, exist_ok=True)
        for name, img in backgrounds.items():
            comp = img.convert("RGBA")
            comp.alpha_composite(character, ((WIDE[0] - main_img.width) // 2, 0))
            comp.resize((WIDE[0] // 4, WIDE[1] // 4)).save(args.preview / f"preview-{name}.png")
    print(f"wrote character lavender ({len(PATCHES) + 1} files) and backgrounds: {', '.join(backgrounds)}")


if __name__ == "__main__":
    main()

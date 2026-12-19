#!/usr/bin/env python3
"""Build a labeled comparison strip PNG and pixel-diff JSON summary from Stage demo shots."""
import json
import sys
from pathlib import Path
from PIL import Image, ImageChops, ImageDraw, ImageStat


def pct_diff(a: Image.Image, b: Image.Image) -> float:
    if a.size != b.size:
        return 100.0
    diff = ImageChops.difference(a.convert("RGB"), b.convert("RGB"))
    stat = ImageStat.Stat(diff)
    # Mean channel delta normalized to 0..100%
    return round(sum(stat.mean) / (3.0 * 255.0) * 100.0, 4)


def main() -> int:
    if len(sys.argv) < 4:
        print("usage: make-strip.py OUT_STRIP.png OUT_DIFF.json LABEL=PATH ...", file=sys.stderr)
        return 2
    out_strip = Path(sys.argv[1])
    out_diff = Path(sys.argv[2])
    items = []
    for spec in sys.argv[3:]:
        label, path_str = spec.split("=", 1)
        p = Path(path_str)
        if p.is_file():
            items.append((label, p, Image.open(p).convert("RGB")))
    if not items:
        print("make-strip: no valid input PNGs", file=sys.stderr)
        return 1

    # Resize each panel cleanly to 640x400 with a 32px dark header bar.
    pw, ph, hdr = 640, 400, 32
    cols = min(len(items), 3)
    rows = (len(items) + cols - 1) // cols
    canvas = Image.new("RGB", (cols * pw + (cols - 1) * 8, rows * (ph + hdr) + (rows - 1) * 8), (16, 18, 26))
    draw = ImageDraw.Draw(canvas)

    base_img = items[0][2]
    diffs = []
    for idx, (label, path, img) in enumerate(items):
        r, c = divmod(idx, cols)
        x = c * (pw + 8)
        y = r * (ph + hdr + 8)
        draw.rectangle([x, y, x + pw - 1, y + hdr - 1], fill=(24, 30, 44))
        d_base = pct_diff(base_img, img)
        d_prev = pct_diff(items[idx - 1][2], img) if idx > 0 else 0.0
        caption = f"{label}  (vs base: {d_base:.2f}%)"
        draw.text((x + 10, y + 9), caption, fill=(220, 234, 250))
        thumb = img.resize((pw, ph), Image.Resampling.LANCZOS)
        canvas.paste(thumb, (x, y + hdr))
        diffs.append({
            "label": label,
            "file": path.name,
            "size": list(img.size),
            "diff_vs_baseline_pct": d_base,
            "diff_vs_prev_pct": d_prev,
        })

    out_strip.parent.mkdir(parents=True, exist_ok=True)
    canvas.save(out_strip)
    out_diff.write_text(json.dumps(diffs, indent=2) + "\n")
    print(f"make-strip: wrote {out_strip} ({canvas.size[0]}x{canvas.size[1]}, {len(items)} panels)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

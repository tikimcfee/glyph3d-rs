#!/usr/bin/env python3
"""Generate a procedural 1024x1024 RGBA8 macOS app icon PNG for Glyph3D Stage.

Uses only the Python standard library (argparse, math, pathlib, struct, zlib).
Renders an Apple HIG-proportioned dark slate squircle with Stage's signature
glowing cyan/blue border and a sleek 3-column tiled window strip silhouette.

Supports `--size` (default 1024), `--out PATH`, and optional `--icon PATH`
passthrough (decodes and resizes an existing PNG to `--size` when supplied).
"""

from __future__ import annotations

import argparse
import math
import struct
import zlib
from pathlib import Path


def _clamp01(v: float) -> float:
    if v <= 0.0:
        return 0.0
    if v >= 1.0:
        return 1.0
    return v


def _paeth(a: int, b: int, c: int) -> int:
    p = a + b - c
    pa = abs(p - a)
    pb = abs(p - b)
    pc = abs(p - c)
    if pa <= pb and pa <= pc:
        return a
    if pb <= pc:
        return b
    return c


def read_rgba_png(path: Path) -> tuple[int, int, bytearray]:
    """Decode an 8-bit non-interlaced RGB/RGBA/Gray/Gray+Alpha PNG via stdlib zlib."""
    data = path.read_bytes()
    if data[:8] != b"\x89PNG\r\n\x1a\n":
        raise ValueError(f"{path}: not a PNG file")
    pos = 8
    width = height = 0
    bit_depth = color_type = interlace = 0
    idat = bytearray()
    while pos + 8 <= len(data):
        length, ctype = struct.unpack(">I4s", data[pos : pos + 8])
        chunk = data[pos + 8 : pos + 8 + length]
        pos += 12 + length
        if ctype == b"IHDR":
            width, height, bit_depth, color_type, _, _, interlace = struct.unpack(
                ">IIBBBBB", chunk
            )
        elif ctype == b"IDAT":
            idat.extend(chunk)
        elif ctype == b"IEND":
            break
    if bit_depth != 8 or interlace != 0 or color_type not in (0, 2, 4, 6):
        raise ValueError(
            f"{path}: unsupported PNG format "
            f"(depth={bit_depth}, color_type={color_type}, interlace={interlace})"
        )
    bpp_map = {0: 1, 2: 3, 4: 2, 6: 4}
    bpp = bpp_map[color_type]
    stride = width * bpp
    raw = zlib.decompress(bytes(idat))
    out = bytearray(width * height * 4)
    prev = bytearray(stride)
    cur = bytearray(stride)
    at = 0
    for y in range(height):
        filt = raw[at]
        row = raw[at + 1 : at + 1 + stride]
        at += 1 + stride
        if filt == 0:
            cur[:] = row
        elif filt == 1:
            for i in range(stride):
                left = cur[i - bpp] if i >= bpp else 0
                cur[i] = (row[i] + left) & 0xFF
        elif filt == 2:
            for i in range(stride):
                cur[i] = (row[i] + prev[i]) & 0xFF
        elif filt == 3:
            for i in range(stride):
                left = cur[i - bpp] if i >= bpp else 0
                cur[i] = (row[i] + ((left + prev[i]) >> 1)) & 0xFF
        elif filt == 4:
            for i in range(stride):
                left = cur[i - bpp] if i >= bpp else 0
                up = prev[i]
                up_left = prev[i - bpp] if i >= bpp else 0
                cur[i] = (row[i] + _paeth(left, up, up_left)) & 0xFF
        else:
            raise ValueError(f"{path}: unknown PNG filter {filt}")
        prev[:] = cur
        dst_base = y * width * 4
        if color_type == 6:
            out[dst_base : dst_base + width * 4] = cur
        elif color_type == 2:
            for x in range(width):
                si = x * 3
                di = dst_base + x * 4
                out[di] = cur[si]
                out[di + 1] = cur[si + 1]
                out[di + 2] = cur[si + 2]
                out[di + 3] = 255
        elif color_type == 4:
            for x in range(width):
                si = x * 2
                di = dst_base + x * 4
                v = cur[si]
                out[di] = v
                out[di + 1] = v
                out[di + 2] = v
                out[di + 3] = cur[si + 1]
        else:  # color_type == 0
            for x in range(width):
                di = dst_base + x * 4
                v = cur[x]
                out[di] = v
                out[di + 1] = v
                out[di + 2] = v
                out[di + 3] = 255
    return width, height, out


def write_rgba_png(path: Path, width: int, height: int, rgba: bytes | bytearray) -> None:
    """Write an 8-bit non-interlaced RGBA PNG using stdlib zlib."""

    def chunk(tag: bytes, body: bytes) -> bytes:
        crc = zlib.crc32(body, zlib.crc32(tag)) & 0xFFFFFFFF
        return struct.pack(">I", len(body)) + tag + body + struct.pack(">I", crc)

    stride = width * 4
    raw = bytearray((stride + 1) * height)
    for y in range(height):
        ro = y * (stride + 1)
        so = y * stride
        raw[ro] = 0
        raw[ro + 1 : ro + 1 + stride] = rgba[so : so + stride]

    ihdr = struct.pack(">IIBBBBB", width, height, 8, 6, 0, 0, 0)
    compressed = zlib.compress(bytes(raw), level=6)
    png = (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", ihdr)
        + chunk(b"IDAT", compressed)
        + chunk(b"IEND", b"")
    )
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(png)


def resample_rgba(
    src: bytearray, sw: int, sh: int, dw: int, dh: int
) -> bytearray:
    """Bilinearly resample premultiplied RGBA8 image from (sw, sh) to (dw, dh)."""
    if sw == dw and sh == dh:
        return bytearray(src)
    out = bytearray(dw * dh * 4)
    sx_scale = sw / dw
    sy_scale = sh / dh
    sw_m1 = sw - 1
    sh_m1 = sh - 1
    for y in range(dh):
        fy = (y + 0.5) * sy_scale - 0.5
        y0 = max(0, min(sh_m1, int(math.floor(fy))))
        y1 = min(sh_m1, y0 + 1)
        ty = _clamp01(fy - y0)
        ity = 1.0 - ty
        row0 = y0 * sw * 4
        row1 = y1 * sw * 4
        dst_row = y * dw * 4
        for x in range(dw):
            fx = (x + 0.5) * sx_scale - 0.5
            x0 = max(0, min(sw_m1, int(math.floor(fx))))
            x1 = min(sw_m1, x0 + 1)
            tx = _clamp01(fx - x0)
            itx = 1.0 - tx

            i00 = row0 + x0 * 4
            i10 = row0 + x1 * 4
            i01 = row1 + x0 * 4
            i11 = row1 + x1 * 4

            w00 = itx * ity
            w10 = tx * ity
            w01 = itx * ty
            w11 = tx * ty

            a00 = src[i00 + 3] / 255.0
            a10 = src[i10 + 3] / 255.0
            a01 = src[i01 + 3] / 255.0
            a11 = src[i11 + 3] / 255.0
            a = w00 * a00 + w10 * a10 + w01 * a01 + w11 * a11
            di = dst_row + x * 4
            if a <= 1e-6:
                continue
            r = (
                w00 * src[i00] * a00
                + w10 * src[i10] * a10
                + w01 * src[i01] * a01
                + w11 * src[i11] * a11
            ) / a
            g = (
                w00 * src[i00 + 1] * a00
                + w10 * src[i10 + 1] * a10
                + w01 * src[i01 + 1] * a01
                + w11 * src[i11 + 1] * a11
            ) / a
            b = (
                w00 * src[i00 + 2] * a00
                + w10 * src[i10 + 2] * a10
                + w01 * src[i01 + 2] * a01
                + w11 * src[i11 + 2] * a11
            ) / a
            out[di] = min(255, int(r + 0.5))
            out[di + 1] = min(255, int(g + 0.5))
            out[di + 2] = min(255, int(b + 0.5))
            out[di + 3] = min(255, int(a * 255.0 + 0.5))
    return out


class Canvas:
    """Compact bounded-box anti-aliased RGBA8 software canvas for Stage icon layers."""

    def __init__(self, size: int) -> None:
        self.size = size
        self.buf = bytearray(size * size * 4)

    def add_glow_rect(
        self,
        x0: float,
        y0: float,
        x1: float,
        y1: float,
        radius: float,
        spread: float,
        color: tuple[float, float, float],
        strength: float,
    ) -> None:
        """Additive/screen-like soft outer glow around a rounded rectangle."""
        s = self.size
        cx = 0.5 * (x0 + x1)
        cy = 0.5 * (y0 + y1)
        hw = 0.5 * (x1 - x0) - radius
        hh = 0.5 * (y1 - y0) - radius
        pad = spread + 2.0
        ix0 = max(0, int(math.floor(x0 - pad)))
        iy0 = max(0, int(math.floor(y0 - pad)))
        ix1 = min(s, int(math.ceil(x1 + pad)))
        iy1 = min(s, int(math.ceil(y1 + pad)))
        cr, cg, cb = color
        inv_spread = 1.0 / max(1.0, spread)
        buf = self.buf
        for y in range(iy0, iy1):
            dy = abs((y + 0.5) - cy) - hh
            oy = dy if dy > 0.0 else 0.0
            oy2 = oy * oy
            row = y * s * 4
            for x in range(ix0, ix1):
                dx = abs((x + 0.5) - cx) - hw
                ox = dx if dx > 0.0 else 0.0
                outside = math.sqrt(ox * ox + oy2)
                inside = min(max(dx, dy), 0.0)
                d = outside + inside - radius
                if d >= spread or d < -2.0:
                    continue
                if d < 0.0:
                    t = 1.0
                else:
                    t = 1.0 - d * inv_spread
                    t = t * t * t
                a = strength * t
                if a <= 0.002:
                    continue
                idx = row + x * 4
                # Soft screen blend so glow illuminates slate without washing out blacks
                br = buf[idx]
                bg = buf[idx + 1]
                bb = buf[idx + 2]
                buf[idx] = min(255, int(br + (cr - br * (cr / 255.0)) * a + 0.5))
                buf[idx + 1] = min(255, int(bg + (cg - bg * (cg / 255.0)) * a + 0.5))
                buf[idx + 2] = min(255, int(bb + (cb - bb * (cb / 255.0)) * a + 0.5))

    def fill_rrect(
        self,
        x0: float,
        y0: float,
        x1: float,
        y1: float,
        radius: float,
        top_color: tuple[float, float, float],
        bot_color: tuple[float, float, float] | None = None,
        alpha: float = 1.0,
        clip_y1: float | None = None,
    ) -> None:
        """Anti-aliased rounded rectangle with optional vertical gradient and bottom clip."""
        s = self.size
        cx = 0.5 * (x0 + x1)
        cy = 0.5 * (y0 + y1)
        r = min(radius, 0.5 * (x1 - x0), 0.5 * (y1 - y0))
        hw = 0.5 * (x1 - x0) - r
        hh = 0.5 * (y1 - y0) - r
        ix0 = max(0, int(math.floor(x0 - 1.5)))
        iy0 = max(0, int(math.floor(y0 - 1.5)))
        ix1 = min(s, int(math.ceil(x1 + 1.5)))
        eff_y1 = y1 if clip_y1 is None else min(y1, clip_y1)
        iy1 = min(s, int(math.ceil(eff_y1 + 1.5)))
        tr, tg, tb = top_color
        br, bg, bb = top_color if bot_color is None else bot_color
        inv_h = 1.0 / max(1.0, y1 - y0)
        buf = self.buf
        for y in range(iy0, iy1):
            py = y + 0.5
            clip_a = 1.0 if clip_y1 is None else _clamp01(clip_y1 - py + 0.5)
            if clip_a <= 0.0:
                continue
            vt = _clamp01((py - y0) * inv_h)
            cr = tr + (br - tr) * vt
            cg = tg + (bg - tg) * vt
            cb = tb + (bb - tb) * vt
            dy = abs(py - cy) - hh
            oy = dy if dy > 0.0 else 0.0
            oy2 = oy * oy
            row = y * s * 4
            for x in range(ix0, ix1):
                dx = abs((x + 0.5) - cx) - hw
                if dx <= 0.0 and dy <= 0.0:
                    d = (dx if dx > dy else dy) - r
                else:
                    ox = dx if dx > 0.0 else 0.0
                    d = math.sqrt(ox * ox + oy2) - r
                cov = 0.5 - d
                if cov <= 0.0:
                    continue
                if cov > 1.0:
                    cov = 1.0
                a = cov * alpha * clip_a
                idx = row + x * 4
                if a >= 0.999:
                    buf[idx] = int(cr + 0.5)
                    buf[idx + 1] = int(cg + 0.5)
                    buf[idx + 2] = int(cb + 0.5)
                else:
                    ia = 1.0 - a
                    buf[idx] = int(buf[idx] * ia + cr * a + 0.5)
                    buf[idx + 1] = int(buf[idx + 1] * ia + cg * a + 0.5)
                    buf[idx + 2] = int(buf[idx + 2] * ia + cb * a + 0.5)

    def stroke_rrect(
        self,
        x0: float,
        y0: float,
        x1: float,
        y1: float,
        radius: float,
        width: float,
        color_tl: tuple[float, float, float],
        color_br: tuple[float, float, float] | None = None,
        alpha: float = 1.0,
    ) -> None:
        """Anti-aliased inner/centered rounded-rectangle border with diagonal gradient."""
        s = self.size
        cx = 0.5 * (x0 + x1)
        cy = 0.5 * (y0 + y1)
        r = min(radius, 0.5 * (x1 - x0), 0.5 * (y1 - y0))
        hw = 0.5 * (x1 - x0) - r
        hh = 0.5 * (y1 - y0) - r
        half_w = 0.5 * width
        pad = half_w + 2.0
        ix0 = max(0, int(math.floor(x0 - pad)))
        iy0 = max(0, int(math.floor(y0 - pad)))
        ix1 = min(s, int(math.ceil(x1 + pad)))
        iy1 = min(s, int(math.ceil(y1 + pad)))
        c0r, c0g, c0b = color_tl
        c1r, c1g, c1b = color_tl if color_br is None else color_br
        inv_span = 1.0 / max(1.0, (x1 - x0) + (y1 - y0))
        buf = self.buf
        for y in range(iy0, iy1):
            py = y + 0.5
            dy = abs(py - cy) - hh
            oy = dy if dy > 0.0 else 0.0
            oy2 = oy * oy
            row = y * s * 4
            for x in range(ix0, ix1):
                px = x + 0.5
                dx = abs(px - cx) - hw
                if dx <= 0.0 and dy <= 0.0:
                    d = (dx if dx > dy else dy) - r
                else:
                    ox = dx if dx > 0.0 else 0.0
                    d = math.sqrt(ox * ox + oy2) - r
                sd = abs(d) - half_w
                cov = 0.5 - sd
                if cov <= 0.0:
                    continue
                if cov > 1.0:
                    cov = 1.0
                a = cov * alpha
                gt = _clamp01(((px - x0) + (py - y0)) * inv_span)
                cr = c0r + (c1r - c0r) * gt
                cg = c0g + (c1g - c0g) * gt
                cb = c0b + (c1b - c0b) * gt
                idx = row + x * 4
                ia = 1.0 - a
                buf[idx] = int(buf[idx] * ia + cr * a + 0.5)
                buf[idx + 1] = int(buf[idx + 1] * ia + cg * a + 0.5)
                buf[idx + 2] = int(buf[idx + 2] * ia + cb * a + 0.5)

    def draw_capsule(
        self,
        ax: float,
        ay: float,
        bx: float,
        by: float,
        radius: float,
        color: tuple[float, float, float],
        alpha: float = 1.0,
    ) -> None:
        """Anti-aliased line segment with rounded endcaps (for crisp prompt chevron)."""
        s = self.size
        pad = radius + 2.0
        ix0 = max(0, int(math.floor(min(ax, bx) - pad)))
        iy0 = max(0, int(math.floor(min(ay, by) - pad)))
        ix1 = min(s, int(math.ceil(max(ax, bx) + pad)))
        iy1 = min(s, int(math.ceil(max(ay, by) + pad)))
        vx = bx - ax
        vy = by - ay
        len2 = max(1e-6, vx * vx + vy * vy)
        cr, cg, cb = color
        buf = self.buf
        for y in range(iy0, iy1):
            py = y + 0.5
            row = y * s * 4
            for x in range(ix0, ix1):
                px = x + 0.5
                t = ((px - ax) * vx + (py - ay) * vy) / len2
                if t < 0.0:
                    t = 0.0
                elif t > 1.0:
                    t = 1.0
                dx = px - (ax + t * vx)
                dy = py - (ay + t * vy)
                d = math.sqrt(dx * dx + dy * dy) - radius
                cov = 0.5 - d
                if cov <= 0.0:
                    continue
                if cov > 1.0:
                    cov = 1.0
                a = cov * alpha
                idx = row + x * 4
                ia = 1.0 - a
                buf[idx] = int(buf[idx] * ia + cr * a + 0.5)
                buf[idx + 1] = int(buf[idx + 1] * ia + cg * a + 0.5)
                buf[idx + 2] = int(buf[idx + 2] * ia + cb * a + 0.5)


def render_stage_icon(size: int) -> bytearray:
    """Render the Glyph3D Stage macOS squircle icon at `size x size` RGBA8."""
    # Apple HIG Big Sur+ icon body occupies 824/1024 of the canvas, corner radius 185/1024.
    cx = cy = size * 0.5
    half = size * (412.0 / 1024.0)
    sq_r = size * (185.0 / 1024.0)
    bx0 = cx - half
    by0 = cy - half
    bw = 2.0 * half
    bh = 2.0 * half

    def ux(u: float) -> float:
        return bx0 + u * bw

    def vy(v: float) -> float:
        return by0 + v * bh

    def sc(k: float) -> float:
        return k * bw

    canvas = Canvas(size)
    buf = canvas.buf

    # 1. Paint dark slate interior background + subtle luminous center glow + 3D stage horizon grid
    #    within the squircle bounding box (masked cleanly in the final pass).
    gx_center = ux(0.50)
    gy_center = vy(0.45)
    inv_glow_r2 = 1.0 / (sc(0.62) ** 2)
    horizon_y = vy(0.73)
    floor_h = max(1.0, by0 + bh - horizon_y)
    iy0 = max(0, int(math.floor(by0 - 2)))
    iy1 = min(size, int(math.ceil(by0 + bh + 2)))
    ix0 = max(0, int(math.floor(bx0 - 2)))
    ix1 = min(size, int(math.ceil(bx0 + bw + 2)))
    inv_bh = 1.0 / max(1.0, bh)
    vp_y = vy(0.56)

    for y in range(iy0, iy1):
        py = y + 0.5
        vt = _clamp01((py - by0) * inv_bh)
        # Vertical dark slate gradient (#151b29 -> #090c14)
        base_r = 21.0 + (9.0 - 21.0) * vt
        base_g = 27.0 + (12.0 - 27.0) * vt
        base_b = 41.0 + (20.0 - 41.0) * vt
        dy_g = py - gy_center
        dy_g2 = dy_g * dy_g

        # Perspective horizontal grid scanline contribution below the strip
        hgrid = 0.0
        in_floor = py > horizon_y
        if in_floor:
            ft = (py - horizon_y) / floor_h
            # Perspective-foreshortened spacing
            z_coord = 2.2 / (ft + 0.28)
            frac = abs((z_coord - round(z_coord)))
            line_w = 0.045 / (ft + 0.25)
            if frac < line_w:
                hgrid = (1.0 - frac / line_w) * 0.14 * _clamp01(ft * 2.5)
            ray_scale = (py - vp_y) / max(1.0, sc(0.28))

        row = y * size * 4
        for x in range(ix0, ix1):
            px = x + 0.5
            dx_g = px - gx_center
            dist2 = (dx_g * dx_g + dy_g2) * inv_glow_r2
            glow = 0.0
            if dist2 < 1.0:
                g1 = 1.0 - dist2
                glow = g1 * g1

            r = base_r + 16.0 * glow
            g = base_g + 42.0 * glow
            b = base_b + 74.0 * glow

            if in_floor:
                grid_a = hgrid
                # Perspective converging rays from vanishing point
                rx = (px - cx) / max(1.0, ray_scale * sc(0.18))
                rfrac = abs(rx - round(rx))
                rthick = 0.028 / max(0.35, ray_scale)
                if rfrac < rthick:
                    ft = (py - horizon_y) / floor_h
                    va = (1.0 - rfrac / rthick) * 0.13 * _clamp01(ft * 2.2)
                    if va > grid_a:
                        grid_a = va
                if grid_a > 0.0:
                    r += (64.0 - r) * grid_a
                    g += (184.0 - g) * grid_a
                    b += (255.0 - b) * grid_a

            idx = row + x * 4
            buf[idx] = min(255, int(r + 0.5))
            buf[idx + 1] = min(255, int(g + 0.5))
            buf[idx + 2] = min(255, int(b + 0.5))
            buf[idx + 3] = 255

    # 2. Left peeking tiled window (inactive column to the left on the scrolling strip)
    lx0, ly0, lx1, ly1 = ux(0.058), vy(0.225), ux(0.246), vy(0.745)
    lr = sc(0.032)
    l_tb = ly0 + sc(0.068)
    canvas.fill_rrect(lx0, ly0, lx1, ly1, lr, (17.0, 22.0, 34.0), (13.0, 17.0, 26.0))
    canvas.fill_rrect(lx0, ly0, lx1, ly1, lr, (24.0, 32.0, 49.0), clip_y1=l_tb)
    canvas.stroke_rrect(lx0, ly0, lx1, ly1, lr, sc(0.008), (52.0, 68.0, 96.0), (40.0, 52.0, 74.0))
    # Subtle title pill + muted code bars on left window
    canvas.fill_rrect(ux(0.092), vy(0.249), ux(0.184), vy(0.268), sc(0.009), (66.0, 88.0, 124.0))
    for v_bar, u_end, col in (
        (0.355, 0.206, (64.0, 84.0, 118.0)),
        (0.425, 0.178, (54.0, 72.0, 102.0)),
        (0.495, 0.214, (68.0, 96.0, 134.0)),
        (0.565, 0.162, (50.0, 66.0, 94.0)),
        (0.635, 0.194, (58.0, 76.0, 108.0)),
    ):
        canvas.fill_rrect(ux(0.092), vy(v_bar), ux(u_end), vy(v_bar + 0.024), sc(0.010), col)

    # 3. Right stacked column (two tiled windows demonstrating vertical column stacking)
    rx0, rx1 = ux(0.754), ux(0.942)
    rr = sc(0.032)
    # 3a. Top-right window
    rt0, rt1 = vy(0.215), vy(0.468)
    rt_tb = rt0 + sc(0.062)
    canvas.fill_rrect(rx0, rt0, rx1, rt1, rr, (18.0, 24.0, 38.0), (13.0, 18.0, 29.0))
    canvas.fill_rrect(rx0, rt0, rx1, rt1, rr, (25.0, 36.0, 56.0), clip_y1=rt_tb)
    canvas.stroke_rrect(rx0, rt0, rx1, rt1, rr, sc(0.008), (58.0, 84.0, 120.0), (42.0, 58.0, 84.0))
    canvas.fill_rrect(ux(0.784), vy(0.237), ux(0.870), vy(0.255), sc(0.009), (74.0, 118.0, 166.0))
    canvas.fill_rrect(ux(0.784), vy(0.320), ux(0.902), vy(0.344), sc(0.010), (76.0, 178.0, 206.0))
    canvas.fill_rrect(ux(0.784), vy(0.376), ux(0.872), vy(0.400), sc(0.010), (88.0, 134.0, 198.0))

    # 3b. Bottom-right window
    rb0, rb1 = vy(0.506), vy(0.755)
    rb_tb = rb0 + sc(0.062)
    canvas.fill_rrect(rx0, rb0, rx1, rb1, rr, (18.0, 24.0, 38.0), (13.0, 18.0, 29.0))
    canvas.fill_rrect(rx0, rb0, rx1, rb1, rr, (25.0, 36.0, 56.0), clip_y1=rb_tb)
    canvas.stroke_rrect(rx0, rb0, rx1, rb1, rr, sc(0.008), (58.0, 84.0, 120.0), (42.0, 58.0, 84.0))
    canvas.fill_rrect(ux(0.784), vy(0.528), ux(0.862), vy(0.546), sc(0.009), (74.0, 118.0, 166.0))
    canvas.fill_rrect(ux(0.784), vy(0.610), ux(0.886), vy(0.634), sc(0.010), (112.0, 154.0, 224.0))
    canvas.fill_rrect(ux(0.784), vy(0.666), ux(0.910), vy(0.690), sc(0.010), (96.0, 184.0, 152.0))

    # 4. Center hero focused Stage window (centered on u=0.50, glowing cyan/blue focus border)
    fx0, fy0, fx1, fy1 = ux(0.284), vy(0.165), ux(0.716), vy(0.782)
    fr = sc(0.044)
    f_tb = fy0 + sc(0.088)
    # Soft outer cyan halo around the focused window
    canvas.add_glow_rect(fx0, fy0, fx1, fy1, fr, sc(0.070), (56.0, 206.0, 255.0), 0.42)
    # Window body & titlebar
    canvas.fill_rrect(fx0, fy0, fx1, fy1, fr, (15.0, 21.0, 34.0), (10.0, 14.0, 23.0))
    canvas.fill_rrect(fx0, fy0, fx1, fy1, fr, (23.0, 37.0, 60.0), (18.0, 29.0, 48.0), clip_y1=f_tb)
    # Crisp hairline divider under titlebar
    canvas.fill_rrect(fx0 + sc(0.008), f_tb - sc(0.004), fx1 - sc(0.008), f_tb + sc(0.004), 0.0, (44.0, 88.0, 136.0))
    # Focused titlebar accent pill + subtle window indicator
    canvas.fill_rrect(ux(0.324), vy(0.197), ux(0.476), vy(0.221), sc(0.012), (82.0, 212.0, 255.0))
    canvas.fill_rrect(ux(0.644), vy(0.200), ux(0.676), vy(0.218), sc(0.009), (86.0, 120.0, 162.0))

    # Crisp glowing cyan `>` prompt chevron + command bar + cyan block cursor
    chev_r = sc(0.0165)
    chev_x0 = ux(0.342)
    chev_xm = ux(0.411)
    chev_yc = vy(0.398)
    chev_dy = sc(0.056)
    canvas.draw_capsule(chev_x0, chev_yc - chev_dy, chev_xm, chev_yc, chev_r, (74.0, 226.0, 255.0))
    canvas.draw_capsule(chev_x0, chev_yc + chev_dy, chev_xm, chev_yc, chev_r, (74.0, 226.0, 255.0))

    # Ice-white command line + luminous cyan block cursor
    canvas.fill_rrect(ux(0.451), vy(0.382), ux(0.578), vy(0.415), sc(0.014), (232.0, 240.0, 250.0))
    cur_x0, cur_y0, cur_x1, cur_y1 = ux(0.598), vy(0.354), ux(0.654), vy(0.443)
    canvas.add_glow_rect(cur_x0, cur_y0, cur_x1, cur_y1, sc(0.012), sc(0.036), (62.0, 224.0, 255.0), 0.45)
    canvas.fill_rrect(cur_x0, cur_y0, cur_x1, cur_y1, sc(0.012), (92.0, 232.0, 255.0), (54.0, 186.0, 255.0))

    # Clean syntax-colored terminal output bars
    canvas.fill_rrect(ux(0.336), vy(0.515), ux(0.474), vy(0.547), sc(0.014), (240.0, 198.0, 116.0))
    canvas.fill_rrect(ux(0.496), vy(0.515), ux(0.654), vy(0.547), sc(0.014), (108.0, 182.0, 255.0))
    canvas.fill_rrect(ux(0.336), vy(0.584), ux(0.542), vy(0.616), sc(0.014), (92.0, 218.0, 196.0))
    canvas.fill_rrect(ux(0.564), vy(0.584), ux(0.636), vy(0.616), sc(0.014), (92.0, 116.0, 154.0))
    canvas.fill_rrect(ux(0.336), vy(0.653), ux(0.448), vy(0.685), sc(0.014), (102.0, 168.0, 246.0))
    canvas.fill_rrect(ux(0.470), vy(0.653), ux(0.596), vy(0.685), sc(0.014), (82.0, 108.0, 146.0))

    # Crisp glowing focused window border drawn on top of window body
    canvas.stroke_rrect(
        fx0,
        fy0,
        fx1,
        fy1,
        fr,
        sc(0.015),
        (92.0, 232.0, 255.0),
        (74.0, 152.0, 255.0),
    )

    # 5. Bottom floating strip/minimap indicator pill
    mx0, my0, mx1, my1 = ux(0.305), vy(0.842), ux(0.695), vy(0.908)
    mr = sc(0.032)
    canvas.fill_rrect(mx0, my0, mx1, my1, mr, (17.0, 25.0, 41.0), (13.0, 19.0, 32.0))
    canvas.stroke_rrect(mx0, my0, mx1, my1, mr, sc(0.007), (52.0, 86.0, 128.0), (42.0, 68.0, 104.0))
    # Mini strip slots inside the pill
    canvas.fill_rrect(ux(0.338), vy(0.862), ux(0.408), vy(0.888), sc(0.011), (66.0, 92.0, 130.0))
    canvas.fill_rrect(ux(0.428), vy(0.858), ux(0.572), vy(0.892), sc(0.014), (78.0, 224.0, 255.0), (66.0, 166.0, 255.0))
    canvas.fill_rrect(ux(0.592), vy(0.862), ux(0.662), vy(0.888), sc(0.011), (66.0, 92.0, 130.0))

    # 6. Final macOS squircle mask + glowing cyan/blue outer rim + soft outer drop shadow
    out = bytearray(size * size * 4)
    sq_hw = half - sq_r
    rim_w = max(2.5, size * (12.0 / 1024.0))
    inner_glow_w = max(6.0, size * (36.0 / 1024.0))
    shadow_dy = size * (14.0 / 1024.0)
    shadow_blur = max(3.0, size * (22.0 / 1024.0))
    inv_rim_w = 1.0 / rim_w
    inv_glow_w = 1.0 / inner_glow_w
    inv_shadow_blur = 1.0 / shadow_blur
    inv_diag = 1.0 / max(1.0, bw + bh)

    # Bounding box covering both squircle body and drop shadow
    sy0 = max(0, int(math.floor(by0 - 4)))
    sy1 = min(size, int(math.ceil(by0 + bh + shadow_dy + shadow_blur + 4)))
    sx0 = max(0, int(math.floor(bx0 - shadow_blur - 4)))
    sx1 = min(size, int(math.ceil(bx0 + bw + shadow_blur + 4)))

    for y in range(sy0, sy1):
        py = y + 0.5
        dy = abs(py - cy) - sq_hw
        oy = dy if dy > 0.0 else 0.0
        oy2 = oy * oy

        sdy = abs((py - shadow_dy) - cy) - sq_hw
        soy = sdy if sdy > 0.0 else 0.0
        soy2 = soy * soy

        row = y * size * 4
        for x in range(sx0, sx1):
            px = x + 0.5
            dx = abs(px - cx) - sq_hw
            if dx <= 0.0 and dy <= 0.0:
                d = (dx if dx > dy else dy) - sq_r
            else:
                ox = dx if dx > 0.0 else 0.0
                d = math.sqrt(ox * ox + oy2) - sq_r

            body_a = 0.5 - d
            if body_a <= 0.0:
                body_a = 0.0
            elif body_a > 1.0:
                body_a = 1.0

            shadow_a = 0.0
            if body_a < 1.0:
                if dx <= 0.0 and sdy <= 0.0:
                    sd = (dx if dx > sdy else sdy) - sq_r
                else:
                    sox = dx if dx > 0.0 else 0.0
                    sd = math.sqrt(sox * sox + soy2) - sq_r
                if sd < shadow_blur:
                    st = _clamp01(1.0 - max(0.0, sd) * inv_shadow_blur)
                    shadow_a = 0.42 * st * st

            if body_a <= 0.0 and shadow_a <= 0.0:
                continue

            idx = row + x * 4
            if body_a <= 0.0:
                # Pure drop shadow (dark navy-black)
                out[idx] = 2
                out[idx + 1] = 6
                out[idx + 2] = 14
                out[idx + 3] = min(255, int(shadow_a * 255.0 + 0.5))
                continue

            br = float(buf[idx])
            bg = float(buf[idx + 1])
            bb = float(buf[idx + 2])

            # Inside distance from squircle boundary (`depth >= 0` inside)
            depth = -d if d < 0.0 else 0.0
            if depth < inner_glow_w:
                # Diagonal cyan (#3ce4ff) -> electric blue (#4a94ff) rim gradient
                gt = _clamp01(((px - bx0) + (py - by0)) * inv_diag)
                rim_r = 60.0 + (74.0 - 60.0) * gt
                rim_g = 228.0 + (148.0 - 228.0) * gt
                rim_b = 255.0

                # Soft inward cyan glow behind the border
                g_t = 1.0 - depth * inv_glow_w
                g_mix = 0.24 * g_t * g_t
                br += (rim_r - br) * g_mix
                bg += (rim_g - bg) * g_mix
                bb += (rim_b - bb) * g_mix

                # Crisp glowing outer border rim
                if depth < rim_w:
                    r_t = 1.0 - depth * inv_rim_w
                    r_mix = 0.88 * (r_t * r_t * (3.0 - 2.0 * r_t))
                    # Subtle crisp highlight on the top arc
                    top_hi = _clamp01(1.0 - (py - by0) / (bh * 0.28)) * 0.18 * r_t
                    br = br * (1.0 - r_mix) + rim_r * r_mix + (255.0 - br) * top_hi
                    bg = bg * (1.0 - r_mix) + rim_g * r_mix + (255.0 - bg) * top_hi
                    bb = bb * (1.0 - r_mix) + rim_b * r_mix + (255.0 - bb) * top_hi

            if body_a >= 0.999:
                out[idx] = min(255, int(br + 0.5))
                out[idx + 1] = min(255, int(bg + 0.5))
                out[idx + 2] = min(255, int(bb + 0.5))
                out[idx + 3] = 255
            else:
                out_a = body_a + shadow_a * (1.0 - body_a)
                inv_out_a = 1.0 / out_a
                s_w = shadow_a * (1.0 - body_a)
                out[idx] = min(255, int((br * body_a + 2.0 * s_w) * inv_out_a + 0.5))
                out[idx + 1] = min(255, int((bg * body_a + 6.0 * s_w) * inv_out_a + 0.5))
                out[idx + 2] = min(255, int((bb * body_a + 14.0 * s_w) * inv_out_a + 0.5))
                out[idx + 3] = min(255, int(out_a * 255.0 + 0.5))

    return out


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument(
        "--out",
        required=True,
        type=Path,
        help="Output RGBA8 PNG path",
    )
    ap.add_argument(
        "--size",
        type=int,
        default=1024,
        help="Output square icon width/height in px (default: 1024)",
    )
    ap.add_argument(
        "--icon",
        type=Path,
        default=None,
        help="Optional existing PNG icon passthrough (resized to --size if needed)",
    )
    args = ap.parse_args()
    if args.size < 16 or args.size > 4096:
        ap.error("--size must be between 16 and 4096")

    if args.icon is not None:
        if not args.icon.is_file():
            ap.error(f"--icon '{args.icon}' does not exist")
        sw, sh, rgba = read_rgba_png(args.icon)
        resized = resample_rgba(rgba, sw, sh, args.size, args.size)
        write_rgba_png(args.out, args.size, args.size, resized)
        return

    icon = render_stage_icon(args.size)
    write_rgba_png(args.out, args.size, args.size, icon)


if __name__ == "__main__":
    main()

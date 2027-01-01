//! Per-commit damage in buffer pixels: what `wl_surface.damage` / `damage_buffer` said changed,
//! carried from a commit to the [`crate::ShmFrame`] the host receives.
//!
//! The contract the host reads (`ShmFrame::damage`): rectangles, in buffer pixels, that changed
//! since the surface's previous frame the host received. A frame whose pixels may all have
//! changed carries one rectangle covering the whole buffer; an empty list means no pixel changed.
//!
//! Three places keep that promise when frames are dropped or clients are vague:
//! - [`DamageAcc`] collects a commit's requests; [`DamageAcc::to_buffer`] maps them to buffer
//!   pixels through `buffer_scale` and `wp_viewport` (any `buffer_transform` is a full frame).
//! - [`union`] merges the damage of a frame nobody saw into the frame that replaced it (same-pass
//!   supersede in the compositor, an undrained frame overwritten in the host's event queue).
//! - [`RowHashes`] narrows a whole-buffer damage (clients that say `0,0,INT32_MAX,INT32_MAX`)
//!   to the row bands whose bytes changed since the surface's previous forwarded frame.
use super::compositor::Rect;

/// Damage requests kept per commit before the commit counts as a full frame.
pub(crate) const MAX_PENDING_DAMAGE: usize = 256;

/// Rectangles one frame carries before it collapses to a full frame.
pub(crate) const MAX_FRAME_DAMAGE_RECTS: usize = 64;

/// The damage requests of one pending commit.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct DamageAcc {
    /// `wl_surface.damage`, surface-local logical px.
    surface: Vec<Rect>,
    /// `wl_surface.damage_buffer`, buffer px.
    buffer: Vec<Rect>,
    /// More requests than [`MAX_PENDING_DAMAGE`]: the commit damages everything.
    overflow: bool,
}

impl DamageAcc {
    pub(crate) fn push_surface(&mut self, r: Rect) {
        self.push(r, false);
    }

    pub(crate) fn push_buffer(&mut self, r: Rect) {
        self.push(r, true);
    }

    fn push(&mut self, r: Rect, buffer: bool) {
        if self.overflow || r.w <= 0 || r.h <= 0 {
            return;
        }
        if self.surface.len() + self.buffer.len() >= MAX_PENDING_DAMAGE {
            self.overflow = true;
            self.surface.clear();
            self.buffer.clear();
            return;
        }
        if buffer {
            self.buffer.push(r);
        } else {
            self.surface.push(r);
        }
    }

    /// Fold a synchronized subsurface's later pending state into this one.
    pub(crate) fn merge(&mut self, other: Self) {
        if other.overflow {
            self.push(Rect::new(0, 0, i32::MAX, i32::MAX), true);
            self.overflow = true;
            self.surface.clear();
            self.buffer.clear();
            return;
        }
        for r in other.surface {
            self.push_surface(r);
        }
        for r in other.buffer {
            self.push_buffer(r);
        }
    }

    /// The commit's damage in buffer px, clipped to `buffer` (`w, h`).
    ///
    /// `scale` and `vp_src` / `vp_dst` are the surface's state as this commit applies it
    /// (`vp_src` in surface-local px, as `wp_viewport.set_source` gives it). A commit that names
    /// no damage, overflows, or uses a buffer transform damages the whole buffer: a client may
    /// skip damage on a new buffer, and a wrong full frame costs bytes, not pixels.
    pub(crate) fn to_buffer(
        &self,
        buffer: (i32, i32),
        scale: i32,
        transform: i32,
        vp_src: Option<(f64, f64, f64, f64)>,
        vp_dst: Option<(i32, i32)>,
    ) -> Vec<Rect> {
        let (bw, bh) = buffer;
        if bw <= 0 || bh <= 0 {
            return Vec::new();
        }
        let full = vec![Rect::new(0, 0, bw, bh)];
        if self.overflow || transform != 0 || (self.surface.is_empty() && self.buffer.is_empty()) {
            return full;
        }
        let sf = f64::from(scale.max(1));
        // Surface-local -> buffer px: through the viewport (src crop in surface px, shown at dst
        // logical px), then buffer_scale.
        let (sx, sy, sw, sh) = vp_src.unwrap_or((0.0, 0.0, f64::from(bw) / sf, f64::from(bh) / sf));
        let (dw, dh) = match vp_dst {
            Some((w, h)) if w > 0 && h > 0 => (f64::from(w), f64::from(h)),
            _ => (sw.round().max(1.0), sh.round().max(1.0)),
        };
        let (kx, ky) = (sw / dw, sh / dh);
        let mut out = Vec::with_capacity(self.surface.len() + self.buffer.len());
        for r in &self.surface {
            let x0 = (sx + f64::from(r.x) * kx) * sf;
            let y0 = (sy + f64::from(r.y) * ky) * sf;
            let x1 = (sx + f64::from(r.right()) * kx) * sf;
            let y1 = (sy + f64::from(r.bottom()) * ky) * sf;
            if let Some(c) = clip_f(x0, y0, x1, y1, bw, bh) {
                out.push(c);
            }
        }
        for r in &self.buffer {
            if let Some(c) = clip(*r, bw, bh) {
                out.push(c);
            }
        }
        if out.is_empty() {
            // Every rectangle fell outside the buffer: nothing the host shows changed.
            return out;
        }
        cap(out, bw, bh)
    }
}

fn clip(r: Rect, bw: i32, bh: i32) -> Option<Rect> {
    let (x0, y0) = (r.x.max(0), r.y.max(0));
    let (x1, y1) = (r.right().min(bw), r.bottom().min(bh));
    (x1 > x0 && y1 > y0).then(|| Rect::new(x0, y0, x1 - x0, y1 - y0))
}

/// Rounds outward so a fractional scale never shrinks damage.
fn clip_f(x0: f64, y0: f64, x1: f64, y1: f64, bw: i32, bh: i32) -> Option<Rect> {
    if ![x0, y0, x1, y1].iter().all(|v| v.is_finite()) {
        return Some(Rect::new(0, 0, bw, bh));
    }
    let lo = |v: f64, max: i32| v.floor().clamp(0.0, f64::from(max)) as i32;
    let hi = |v: f64, max: i32| v.ceil().clamp(0.0, f64::from(max)) as i32;
    let (x0, y0, x1, y1) = (lo(x0, bw), lo(y0, bh), hi(x1, bw), hi(y1, bh));
    (x1 > x0 && y1 > y0).then(|| Rect::new(x0, y0, x1 - x0, y1 - y0))
}

/// Whether `rects` covers the whole `bw x bh` buffer with one rectangle.
pub(crate) fn is_full(rects: &[Rect], bw: i32, bh: i32) -> bool {
    rects
        .iter()
        .any(|r| r.x <= 0 && r.y <= 0 && r.right() >= bw && r.bottom() >= bh)
}

fn cap(rects: Vec<Rect>, bw: i32, bh: i32) -> Vec<Rect> {
    if rects.len() > MAX_FRAME_DAMAGE_RECTS || is_full(&rects, bw, bh) {
        vec![Rect::new(0, 0, bw, bh)]
    } else {
        rects
    }
}

/// Damage of a frame nobody saw (`old`, on an `old_size` buffer) merged into the frame that
/// replaced it (`new`, on a `new_size` buffer): a size change is a full frame.
pub(crate) fn union(
    old: &[Rect],
    old_size: (i32, i32),
    mut new: Vec<Rect>,
    new_size: (i32, i32),
) -> Vec<Rect> {
    let (bw, bh) = new_size;
    if old_size != new_size {
        return if bw > 0 && bh > 0 {
            vec![Rect::new(0, 0, bw, bh)]
        } else {
            Vec::new()
        };
    }
    new.extend_from_slice(old);
    if new.is_empty() {
        return new;
    }
    cap(new, bw, bh)
}

/// 64-bit hash of one row of pixels. Each step (`rotl`, xor, odd multiply) is a bijection of the
/// running state, so two rows that differ in a single 8-byte word always hash differently.
pub(crate) fn row_hash(row: &[u8]) -> u64 {
    const K: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut h = row.len() as u64;
    let (words, rem) = row.as_chunks::<8>();
    for w in words {
        h = (h.rotate_left(5) ^ u64::from_le_bytes(*w)).wrapping_mul(K);
    }
    let mut tail = [0u8; 8];
    tail[..rem.len()].copy_from_slice(rem);
    (h.rotate_left(5) ^ u64::from_le_bytes(tail)).wrapping_mul(K)
}

/// The row hashes of a surface's last forwarded frame.
#[derive(Clone, Debug, Default)]
pub(crate) struct RowHashes {
    size: (i32, i32),
    format: u32,
    rows: Vec<u64>,
}

impl RowHashes {
    /// The damage to forward for a frame of `data` (`size`, tightly packed rows of
    /// `size.0 * 4` bytes, pixel `format`) whose commit damaged `damage`, updating the stored
    /// hashes to this frame.
    ///
    /// The first frame, or one after a size or format change, is full. A whole-buffer damage
    /// is narrowed to the bands of rows whose bytes changed; a partial one is kept as is and
    /// only its rows are re-hashed.
    pub(crate) fn narrow(
        prev: Option<&mut Self>,
        size: (i32, i32),
        format: u32,
        data: &[u8],
        damage: Vec<Rect>,
    ) -> (Vec<Rect>, Option<Self>) {
        let (bw, bh) = size;
        let stride = usize::try_from(bw).unwrap_or(0) * 4;
        let rows = usize::try_from(bh).unwrap_or(0);
        if stride == 0 || rows == 0 || data.len() < stride * rows {
            return (damage, None);
        }
        let row = |y: usize| &data[y * stride..(y + 1) * stride];
        match prev {
            Some(p) if p.size == size && p.format == format && p.rows.len() == rows => {
                if is_full(&damage, bw, bh) {
                    let mut bands = Vec::new();
                    let mut start: Option<usize> = None;
                    for (y, stored) in p.rows.iter_mut().enumerate() {
                        let h = row_hash(row(y));
                        let changed = h != *stored;
                        *stored = h;
                        match (changed, start) {
                            (true, None) => start = Some(y),
                            (false, Some(s)) => {
                                bands.push(band(s, y, bw));
                                start = None;
                            }
                            _ => {}
                        }
                    }
                    if let Some(s) = start {
                        bands.push(band(s, rows, bw));
                    }
                    (cap_bands(bands, bw, bh), None)
                } else {
                    for r in &damage {
                        let y0 = usize::try_from(r.y.max(0)).unwrap_or(0);
                        let y1 = usize::try_from(r.bottom().min(bh)).unwrap_or(0);
                        for (y, stored) in p.rows.iter_mut().enumerate().take(y1).skip(y0) {
                            *stored = row_hash(row(y));
                        }
                    }
                    (damage, None)
                }
            }
            _ => {
                let fresh = Self {
                    size,
                    format,
                    rows: (0..rows).map(|y| row_hash(row(y))).collect(),
                };
                (vec![Rect::new(0, 0, bw, bh)], Some(fresh))
            }
        }
    }
}

fn band(y0: usize, y1: usize, bw: i32) -> Rect {
    let y0 = i32::try_from(y0).unwrap_or(i32::MAX);
    let y1 = i32::try_from(y1).unwrap_or(i32::MAX);
    Rect::new(0, y0, bw, y1 - y0)
}

fn cap_bands(bands: Vec<Rect>, bw: i32, bh: i32) -> Vec<Rect> {
    if bands.len() > MAX_FRAME_DAMAGE_RECTS {
        vec![Rect::new(0, 0, bw, bh)]
    } else {
        bands
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn acc(surface: &[Rect], buffer: &[Rect]) -> DamageAcc {
        let mut a = DamageAcc::default();
        for r in surface {
            a.push_surface(*r);
        }
        for r in buffer {
            a.push_buffer(*r);
        }
        a
    }

    #[test]
    fn surface_damage_scales_by_buffer_scale_and_clips() {
        let a = acc(&[Rect::new(10, 5, 20, 10), Rect::new(90, 90, 50, 50)], &[]);
        assert_eq!(
            a.to_buffer((200, 200), 2, 0, None, None),
            vec![Rect::new(20, 10, 40, 20), Rect::new(180, 180, 20, 20)]
        );
    }

    #[test]
    fn viewport_maps_surface_damage_through_crop_and_destination() {
        // Buffer 400x400 at scale 1, source crop (100,100)+200x200 shown at 100x100 logical:
        // one logical px is two buffer px, offset by the crop origin.
        let a = acc(&[Rect::new(10, 10, 5, 5)], &[]);
        assert_eq!(
            a.to_buffer(
                (400, 400),
                1,
                0,
                Some((100.0, 100.0, 200.0, 200.0)),
                Some((100, 100))
            ),
            vec![Rect::new(120, 120, 10, 10)]
        );
    }

    #[test]
    fn buffer_damage_is_kept_in_buffer_px_and_unbounded_is_full() {
        let a = acc(&[], &[Rect::new(3, 4, 5, 6)]);
        assert_eq!(
            a.to_buffer((100, 50), 2, 0, None, None),
            vec![Rect::new(3, 4, 5, 6)]
        );
        let unbounded = acc(&[], &[Rect::new(0, 0, i32::MAX, i32::MAX)]);
        assert_eq!(
            unbounded.to_buffer((100, 50), 1, 0, None, None),
            vec![Rect::new(0, 0, 100, 50)]
        );
    }

    #[test]
    fn no_damage_transform_or_overflow_is_a_full_frame() {
        let full = vec![Rect::new(0, 0, 64, 32)];
        assert_eq!(
            DamageAcc::default().to_buffer((64, 32), 1, 0, None, None),
            full
        );
        let a = acc(&[Rect::new(1, 1, 2, 2)], &[]);
        assert_eq!(a.to_buffer((64, 32), 1, 1, None, None), full);
        let mut many = DamageAcc::default();
        for i in 0..=MAX_PENDING_DAMAGE as i32 {
            many.push_buffer(Rect::new(i % 60, 0, 1, 1));
        }
        assert_eq!(many.to_buffer((64, 32), 1, 0, None, None), full);
    }

    #[test]
    fn union_keeps_both_and_collapses_on_size_change_or_cap() {
        let old = [Rect::new(0, 0, 4, 4)];
        let new = vec![Rect::new(10, 10, 4, 4)];
        assert_eq!(
            union(&old, (100, 100), new.clone(), (100, 100)),
            vec![Rect::new(10, 10, 4, 4), Rect::new(0, 0, 4, 4)]
        );
        assert_eq!(
            union(&old, (100, 100), new, (120, 100)),
            vec![Rect::new(0, 0, 120, 100)]
        );
        let many: Vec<Rect> = (0..MAX_FRAME_DAMAGE_RECTS as i32)
            .map(|i| Rect::new(i, 0, 1, 1))
            .collect();
        assert_eq!(
            union(&old, (100, 100), many, (100, 100)),
            vec![Rect::new(0, 0, 100, 100)]
        );
    }

    fn frame(w: usize, h: usize, fill: impl Fn(usize, usize) -> u8) -> Vec<u8> {
        (0..h)
            .flat_map(|y| (0..w * 4).map(move |x| (y, x)))
            .map(|(y, x)| fill(x, y))
            .collect()
    }

    #[test]
    fn row_hash_narrows_whole_buffer_damage_to_changed_bands() {
        let (w, h) = (8usize, 10usize);
        let size = (w as i32, h as i32);
        let full = vec![Rect::new(0, 0, 8, 10)];
        let a = frame(w, h, |_, _| 7);
        let (first, fresh) = RowHashes::narrow(None, size, 1, &a, full.clone());
        assert_eq!(first, full, "first frame is full");
        let mut hashes = fresh.expect("fresh hashes");

        // Rows 2..4 and 9 change; the client still says "everything".
        let b = frame(w, h, |x, y| {
            if (2..4).contains(&y) || y == 9 {
                x as u8
            } else {
                7
            }
        });
        let (narrowed, none) = RowHashes::narrow(Some(&mut hashes), size, 1, &b, full.clone());
        assert!(none.is_none());
        assert_eq!(narrowed, vec![Rect::new(0, 2, 8, 2), Rect::new(0, 9, 8, 1)]);

        // Identical bytes again: nothing changed.
        let (same, _) = RowHashes::narrow(Some(&mut hashes), size, 1, &b, full.clone());
        assert!(same.is_empty());

        // A precise partial damage passes through and refreshes only its rows' hashes.
        let c = frame(w, h, |x, y| {
            if y == 5 {
                1 + x as u8
            } else if (2..4).contains(&y) || y == 9 {
                x as u8
            } else {
                7
            }
        });
        let partial = vec![Rect::new(2, 5, 3, 1)];
        let (kept, _) = RowHashes::narrow(Some(&mut hashes), size, 1, &c, partial.clone());
        assert_eq!(kept, partial);
        let (after, _) = RowHashes::narrow(Some(&mut hashes), size, 1, &c, full.clone());
        assert!(
            after.is_empty(),
            "row 5's hash was refreshed by the partial frame"
        );

        // A format change is full again.
        let (fmt, _) = RowHashes::narrow(Some(&mut hashes), size, 0, &c, full.clone());
        assert_eq!(fmt, full);
    }

    #[test]
    fn row_hash_separates_single_word_changes() {
        let a = [0u8; 20];
        for i in 0..20 {
            let mut b = a;
            b[i] = 1;
            assert_ne!(row_hash(&a), row_hash(&b), "byte {i}");
        }
    }
}

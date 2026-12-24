//! Recorded choice tape (`Tape`) and `bt1_` witness replay codec.
//!
//! Adapted from `anomalyco/blood` (`std/tape.blood`, MIT License — see `NOTICE`).
//!
//! Choice `0` is always the simplest value, variant, or fault-free path so ShortLex shrinking
//! automatically minimizes payloads and strips away irrelevant faults. Pre-reserved tapes run
//! `pick` with zero heap allocations.

use std::fmt;

/// Deterministic SplitMix64 PRNG backing fresh [`Tape`] exploration draws.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rng {
    state: u64,
}

impl Rng {
    /// Create a seeded PRNG.
    #[inline]
    #[must_use]
    pub const fn seeded(seed: u64) -> Self {
        Self { state: seed }
    }

    /// Generate the next uniform `u64`.
    #[inline]
    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Generate a uniform integer in `0..bound` (unbiased Lemire/rejection sampling).
    /// Returns `0` if `bound <= 1`.
    #[inline]
    pub fn below(&mut self, bound: u64) -> u64 {
        if bound <= 1 {
            return 0;
        }
        let zone = u64::MAX - (u64::MAX % bound);
        loop {
            let x = self.next_u64();
            if x < zone {
                return x % bound;
            }
        }
    }
}

/// Recorded draws for one collection element or trial step (`start..end` counted by `len_slot`),
/// enabling single-try span deletion during ShortLex shrinking.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Span {
    pub len_slot: usize,
    pub start: usize,
    pub end: usize,
}

/// How a [`Tape`] reads its draw record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TapeMode {
    /// Fresh seeded exploration (records every drawn choice).
    Explore,
    /// Clamping shrink candidate replay (out-of-width draws clamp to `0`; EOF draws from seed 0).
    ShrinkCandidate,
    /// Strict `bt1_` witness replay (any out-of-width, EOF, or trailing unread draw flags [`Drift`]).
    StrictReplay,
}

/// First mismatch encountered during a [`TapeMode::StrictReplay`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Drift {
    /// Draw index where drift occurred.
    pub at: usize,
    /// Requested width (`0` when replay ran past EOF).
    pub width: u64,
}

/// Named witness note captured via [`Tape::show`] when tracing is enabled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Note {
    pub name: String,
    pub value: String,
}

/// Recorded choice stream behind property tests, simulations, and ShortLex shrinking.
#[derive(Clone, Debug)]
pub struct Tape {
    draws: Vec<u64>,
    spans: Vec<Span>,
    at: usize,
    rejected: bool,
    rng: Rng,
    mode: TapeMode,
    bad: Option<Drift>,
    max_draws: usize,
    draw_limit_triggered: bool,
    tracing: bool,
    notes: Vec<Note>,
    zeros_only: bool,
    bias_edges: bool,
}

impl Tape {
    /// Fresh uniform exploration tape seeded with `seed`.
    #[must_use]
    pub fn fresh(seed: u64) -> Self {
        Self {
            draws: Vec::new(),
            spans: Vec::new(),
            at: 0,
            rejected: false,
            rng: Rng::seeded(seed),
            mode: TapeMode::Explore,
            bad: None,
            max_draws: 0,
            draw_limit_triggered: false,
            tracing: false,
            notes: Vec::new(),
            zeros_only: false,
            bias_edges: false,
        }
    }

    /// Fresh exploration tape with pre-allocated draw capacity (0 heap allocs while under `cap`).
    #[must_use]
    pub fn fresh_with_capacity(seed: u64, cap: usize) -> Self {
        let mut t = Self::fresh(seed);
        t.draws.reserve(cap);
        t
    }

    /// Fresh exploration tape with 1-in-8 boundary-edge bias on `uint_span` / `int_span`.
    #[must_use]
    pub fn fresh_biased(seed: u64) -> Self {
        let mut t = Self::fresh(seed);
        t.bias_edges = true;
        t
    }

    /// Fresh exploration tape whose raw fresh draws return `0` (probing the simplest input first).
    #[must_use]
    pub fn zeros() -> Self {
        let mut t = Self::fresh(0);
        t.zeros_only = true;
        t
    }

    /// Clamping shrink-candidate replay tape over `draws`.
    #[must_use]
    pub fn replaying(draws: Vec<u64>) -> Self {
        Self {
            draws,
            spans: Vec::new(),
            at: 0,
            rejected: false,
            rng: Rng::seeded(0),
            mode: TapeMode::ShrinkCandidate,
            bad: None,
            max_draws: 0,
            draw_limit_triggered: false,
            tracing: false,
            notes: Vec::new(),
            zeros_only: false,
            bias_edges: false,
        }
    }

    /// Strict replay tape over `draws` (records [`Drift`] on out-of-width, EOF, or trailing draws).
    #[must_use]
    pub fn replaying_strict(draws: Vec<u64>) -> Self {
        let mut t = Self::replaying(draws);
        t.mode = TapeMode::StrictReplay;
        t
    }

    /// Set upper draw limit for strict replay (`0` disables).
    #[inline]
    pub fn set_draw_limit(&mut self, limit: usize) {
        self.max_draws = limit;
        self.draw_limit_triggered = false;
    }

    /// Check cooperatively whether the next draw would hit `max_draws`.
    ///
    /// Draw limits are cooperative: variable-length generator loops (especially any loop waiting
    /// for a non-zero draw) should check `draw_limit_hit()` before drawing because `Tape::zeros()`
    /// and strict-replay EOF return `0`.
    #[inline]
    pub fn draw_limit_hit(&mut self) -> bool {
        if self.max_draws > 0 && self.at >= self.max_draws {
            self.draw_limit_triggered = true;
            true
        } else {
            false
        }
    }

    /// Whether [`Self::draw_limit_hit`] fired during this run.
    #[inline]
    #[must_use]
    pub const fn draw_limit_triggered(&self) -> bool {
        self.draw_limit_triggered
    }

    /// Enable or disable [`Self::show`] witness note recording (off by default during trials).
    #[inline]
    pub fn set_tracing(&mut self, enabled: bool) {
        self.tracing = enabled;
    }

    /// Record a named witness note when tracing is active (no-op with zero allocs when off).
    pub fn show(&mut self, name: &str, value: impl fmt::Display) {
        if self.tracing {
            self.notes.push(Note {
                name: name.to_owned(),
                value: value.to_string(),
            });
        }
    }

    /// Captured witness notes from [`Self::show`].
    #[inline]
    #[must_use]
    pub fn notes(&self) -> &[Note] {
        &self.notes
    }

    /// Mark this trial as rejected (assumption failed); returns `cond` for chaining.
    #[inline]
    pub fn assume(&mut self, cond: bool) -> bool {
        if !cond {
            self.rejected = true;
        }
        cond
    }

    /// Mark this trial rejected directly.
    #[inline]
    pub fn reject(&mut self) {
        self.rejected = true;
    }

    /// Whether [`Self::assume`] or [`Self::reject`] rejected this trial.
    #[inline]
    #[must_use]
    pub const fn is_rejected(&self) -> bool {
        self.rejected
    }

    /// First strict-replay [`Drift`], if any.
    #[inline]
    #[must_use]
    pub const fn drift(&self) -> Option<Drift> {
        self.bad
    }

    /// Check exact consumption on a strict replay: `None` if exact, `Some(reason)` on drift or
    /// trailing unread draws.
    #[must_use]
    pub fn check_exact(&self) -> Option<String> {
        if let Some(d) = self.bad {
            return Some(if d.width == 0 {
                format!("witness ended before draw {}", d.at)
            } else {
                format!("witness draw {} does not fit width {}", d.at, d.width)
            });
        }
        let held = self.draws.len();
        if self.at == held {
            None
        } else {
            Some(format!(
                "witness holds {held} draws, the run read {}",
                self.at
            ))
        }
    }

    /// All draws recorded so far.
    #[inline]
    #[must_use]
    pub fn draws(&self) -> &[u64] {
        &self.draws
    }

    /// Consumed prefix `draws[..at]`.
    #[inline]
    #[must_use]
    pub fn used_draws(&self) -> Vec<u64> {
        let n = self.at.min(self.draws.len());
        self.draws[..n].to_vec()
    }

    /// Number of draws consumed so far.
    #[inline]
    #[must_use]
    pub const fn cursor(&self) -> usize {
        self.at
    }

    /// Recorded element/step spans.
    #[inline]
    #[must_use]
    pub fn spans(&self) -> &[Span] {
        &self.spans
    }

    /// Clear recorded spans (useful when replaying a candidate tape in place).
    #[inline]
    pub fn clear_spans(&mut self) {
        self.spans.clear();
    }

    /// Record a marked element/step span (`start..end` counted by `len_slot`).
    #[inline]
    pub fn record_span(&mut self, span: Span) {
        if span.start <= span.end {
            self.spans.push(span);
        }
    }

    /// Set spans directly (used by [`crate::shrink::ShrinkCursor`]).
    #[inline]
    pub fn set_spans(&mut self, spans: Vec<Span>) {
        self.spans = spans;
    }

    #[inline]
    fn note_drift(&mut self, width: u64) {
        if self.mode == TapeMode::StrictReplay && self.bad.is_none() {
            self.bad = Some(Drift { at: self.at, width });
        }
    }

    /// Draw a choice in `0..n` (panics if `n == 0` in debug; returns `0` if `n <= 1`).
    ///
    /// Pre-reserved tapes perform **zero heap allocations**.
    #[inline]
    pub fn pick(&mut self, n: u64) -> u64 {
        debug_assert!(n >= 1, "Tape::pick requires n >= 1");
        if n <= 1 {
            return self.pick_unit();
        }
        let v = if self.at < self.draws.len() {
            let old = self.draws[self.at];
            if old < n {
                old
            } else {
                self.note_drift(n);
                0
            }
        } else if self.mode == TapeMode::StrictReplay {
            self.note_drift(0);
            if self.max_draws == 0 || self.draws.len() < self.max_draws {
                self.draws.push(0);
            }
            0
        } else {
            let x = if self.mode == TapeMode::Explore && self.zeros_only {
                0
            } else {
                self.rng.below(n)
            };
            self.draws.push(x);
            x
        };
        self.at = self.at.saturating_add(1);
        v
    }

    #[inline]
    fn pick_unit(&mut self) -> u64 {
        if self.at < self.draws.len() {
            let old = self.draws[self.at];
            if old != 0 {
                self.note_drift(1);
            }
        } else if self.mode == TapeMode::StrictReplay {
            self.note_drift(0);
            if self.max_draws == 0 || self.draws.len() < self.max_draws {
                self.draws.push(0);
            }
        } else {
            self.draws.push(0);
        }
        self.at = self.at.saturating_add(1);
        0
    }

    /// Draw an arbitrary `u64` (choice `0` on `zeros()`).
    #[inline]
    pub fn pick_u64(&mut self) -> u64 {
        let v = if self.at < self.draws.len() {
            self.draws[self.at]
        } else if self.mode == TapeMode::StrictReplay {
            self.note_drift(0);
            if self.max_draws == 0 || self.draws.len() < self.max_draws {
                self.draws.push(0);
            }
            0
        } else {
            let x = if self.mode == TapeMode::Explore && self.zeros_only {
                0
            } else {
                self.rng.next_u64()
            };
            self.draws.push(x);
            x
        };
        self.at = self.at.saturating_add(1);
        v
    }

    /// Draw a boolean (`0 => false`, `1 => true`).
    #[inline]
    pub fn bool(&mut self) -> bool {
        self.pick(2) != 0
    }

    /// Draw an unsigned integer in `lo..=hi` (if `lo >= hi`, draws width-1 and returns `lo`).
    /// Choice `0` maps to `lo`, so shrinking lowers toward `lo`.
    pub fn uint_span(&mut self, lo: u64, hi: u64) -> u64 {
        if lo >= hi {
            let _ = self.pick(1);
            return lo;
        }
        let span = hi - lo;
        let off = self.pick_span_off(span, None);
        lo.saturating_add(off)
    }

    /// Draw a signed integer in `lo..=hi` as an exact bijection over offsets `0..=(hi - lo)`.
    ///
    /// Strictly non-negative spans (`lo >= 0`) rise monotonically from `lo`; strictly non-positive
    /// spans (`hi <= 0`) descend monotonically from `hi`; spans strictly crossing `0` (`lo < 0 < hi`)
    /// zig-zag `0, 1, -1, 2, -2, ...` outward up to `2 * min(hi, -lo)` before continuing
    /// monotonically to the farther endpoint, so lowering a draw never increases `|x|` and
    /// `i64::MIN..=i64::MAX` never overflows.
    pub fn int_span(&mut self, lo: i64, hi: i64) -> i64 {
        if lo >= hi {
            let _ = self.pick(1);
            return lo;
        }
        let span = hi.cast_unsigned().wrapping_sub(lo.cast_unsigned());
        if lo >= 0 {
            let off = self.pick_span_off(span, None);
            lo.cast_unsigned().wrapping_add(off).cast_signed()
        } else if hi <= 0 {
            let off = self.pick_span_off(span, None);
            hi.cast_unsigned().wrapping_sub(off).cast_signed()
        } else {
            let pos = hi.cast_unsigned();
            let neg = 0u64.wrapping_sub(lo.cast_unsigned());
            let m = pos.min(neg);
            // `m <= i64::MAX as u64`, so `2 * m <= u64::MAX - 1` never overflows.
            let both = m << 1;
            let nearer = if pos > neg { both } else { both - 1 };
            let off = self.pick_span_off(span, Some(nearer));
            if off == 0 {
                0
            } else if off <= both {
                if (off & 1) != 0 {
                    ((off >> 1) + 1).cast_signed()
                } else {
                    0u64.wrapping_sub(off >> 1).cast_signed()
                }
            } else {
                let mag = m.wrapping_add(off - both);
                if pos > neg {
                    mag.cast_signed()
                } else {
                    0u64.wrapping_sub(mag).cast_signed()
                }
            }
        }
    }

    fn pick_span_off(&mut self, max_off: u64, extra_edge: Option<u64>) -> u64 {
        if self.mode == TapeMode::Explore
            && self.bias_edges
            && !self.zeros_only
            && self.at >= self.draws.len()
            && self.rng.below(8) == 0
        {
            let choices = if extra_edge.is_some() { 5 } else { 4 };
            let edge = match self.rng.below(choices) {
                0 => 0,
                1 => max_off,
                2 => 1.min(max_off),
                3 => max_off.saturating_sub(1),
                _ => extra_edge.unwrap_or(max_off).min(max_off),
            };
            self.draws.push(edge);
            self.at = self.at.saturating_add(1);
            return edge;
        }
        if max_off == u64::MAX {
            return self.pick_u64();
        }
        self.pick(max_off + 1)
    }

    /// Draw a `Vec<T>` of length `0..=max_len`, recording each element's [`Span`] so ShortLex
    /// shrinking can delete whole elements in one try.
    pub fn vec<T>(&mut self, max_len: usize, mut elem: impl FnMut(&mut Self) -> T) -> Vec<T> {
        let len_slot = self.at;
        let len = self.pick(max_len as u64 + 1) as usize;
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            let start = self.at;
            out.push(elem(self));
            let end = self.at;
            self.record_span(Span {
                len_slot,
                start,
                end,
            });
        }
        out
    }

    /// Draw up to `max_len` raw bytes (`0..=255`).
    pub fn bytes(&mut self, max_len: usize) -> Vec<u8> {
        self.vec(max_len, |t| t.pick(256) as u8)
    }

    /// Draw a printable ASCII string of length `0..=max_len` (`'a'` = choice 0 so shrinking lands
    /// on `'a'`).
    pub fn ascii(&mut self, max_len: usize) -> String {
        let len_slot = self.at;
        let len = self.pick(max_len as u64 + 1) as usize;
        let mut out = String::with_capacity(len);
        for _ in 0..len {
            let start = self.at;
            let k = self.pick(95) as u8;
            // Choice 0 maps to 'a' (0x61), then rotates cleanly over 0x20..=0x7e.
            let ch = 0x20 + ((k + (b'a' - 0x20)) % 95);
            out.push(ch as char);
            let end = self.at;
            self.record_span(Span {
                len_slot,
                start,
                end,
            });
        }
        out
    }
}

/// Remove `span` from `draws` and decrement `draws[span.len_slot]` when in bounds.
#[must_use]
pub fn delete_span(draws: &[u64], span: Span) -> Vec<u64> {
    let mut out = Vec::with_capacity(
        draws
            .len()
            .saturating_sub(span.end.saturating_sub(span.start)),
    );
    for (idx, &val) in draws.iter().enumerate() {
        if idx >= span.start && idx < span.end {
            continue;
        }
        if idx == span.len_slot && val > 0 {
            out.push(val - 1);
        } else {
            out.push(val);
        }
    }
    out
}

/// Replace `draws[slot]` with `val`.
#[must_use]
pub fn replace_slot(draws: &[u64], slot: usize, val: u64) -> Vec<u64> {
    let mut out = draws.to_vec();
    if let Some(target) = out.get_mut(slot) {
        *target = val;
    }
    out
}

// ── bt1_ witness token codec (LEB128 varint + URL-safe unpadded base64) ────────────────────────

/// Decoded `bt1_` witness replay token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplayToken {
    pub suite: String,
    pub draws: Vec<u64>,
}

const TOKEN_PREFIX: &str = "bt1_";
const B64_ENC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

fn push_varint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let mut b = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            b |= 0x80;
        }
        out.push(b);
        if v == 0 {
            break;
        }
    }
}

fn read_varint(bytes: &[u8], pos: &mut usize) -> Result<u64, String> {
    let mut shift = 0u32;
    let mut acc = 0u64;
    loop {
        let &b = bytes
            .get(*pos)
            .ok_or_else(|| "truncated varint in bt1_ token".to_owned())?;
        *pos += 1;
        if shift >= 64 || (shift == 63 && (b & 0x7f) > 1) {
            return Err("varint overflow in bt1_ token".to_owned());
        }
        acc |= u64::from(b & 0x7f) << shift;
        if (b & 0x80) == 0 {
            if shift > 0 && b == 0 {
                return Err("non-canonical trailing zero byte in varint".to_owned());
            }
            return Ok(acc);
        }
        shift += 7;
    }
}

fn b64url_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let mut i = 0;
    while i < input.len() {
        let b0 = input[i];
        let b1 = input.get(i + 1).copied().unwrap_or(0);
        let b2 = input.get(i + 2).copied().unwrap_or(0);
        out.push(B64_ENC[(b0 >> 2) as usize] as char);
        out.push(B64_ENC[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if i + 1 < input.len() {
            out.push(B64_ENC[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        }
        if i + 2 < input.len() {
            out.push(B64_ENC[(b2 & 0x3f) as usize] as char);
        }
        i += 3;
    }
    out
}

fn b64url_val(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'-' => Some(62),
        b'_' => Some(63),
        _ => None,
    }
}

fn b64url_decode(s: &str) -> Result<Vec<u8>, String> {
    let bytes = s.as_bytes();
    if bytes.len() % 4 == 1 {
        return Err("invalid base64url length in bt1_ token".to_owned());
    }
    let mut out = Vec::with_capacity((bytes.len() * 3) / 4);
    let mut i = 0;
    while i < bytes.len() {
        let rem = bytes.len() - i;
        let v0 = b64url_val(bytes[i]).ok_or_else(|| "invalid base64url char".to_owned())?;
        let v1 = b64url_val(bytes[i + 1]).ok_or_else(|| "invalid base64url char".to_owned())?;
        out.push((v0 << 2) | (v1 >> 4));
        if rem >= 3 {
            let v2 = b64url_val(bytes[i + 2]).ok_or_else(|| "invalid base64url char".to_owned())?;
            out.push((v1 << 4) | (v2 >> 2));
            if rem >= 4 {
                let v3 =
                    b64url_val(bytes[i + 3]).ok_or_else(|| "invalid base64url char".to_owned())?;
                out.push((v2 << 6) | v3);
            } else if (v2 & 0x03) != 0 {
                return Err("non-canonical trailing base64url bits".to_owned());
            }
        } else if (v1 & 0x0f) != 0 {
            return Err("non-canonical trailing base64url bits".to_owned());
        }
        i += 4;
    }
    Ok(out)
}

/// Encode `(suite, draws)` as a compact copy-pasteable `bt1_...` witness replay token.
#[must_use]
pub fn encode_token(suite: &str, draws: &[u64]) -> String {
    let mut payload = Vec::with_capacity(8 + suite.len() + draws.len() * 2);
    push_varint(&mut payload, suite.len() as u64);
    payload.extend_from_slice(suite.as_bytes());
    push_varint(&mut payload, draws.len() as u64);
    for &d in draws {
        push_varint(&mut payload, d);
    }
    let mut out = String::with_capacity(TOKEN_PREFIX.len() + payload.len().div_ceil(3) * 4);
    out.push_str(TOKEN_PREFIX);
    out.push_str(&b64url_encode(&payload));
    out
}

/// Decode a `bt1_...` witness replay token, rejecting malformed or trailing garbage.
pub fn decode_token(token: &str) -> Result<ReplayToken, String> {
    let body = token
        .strip_prefix(TOKEN_PREFIX)
        .ok_or_else(|| "replay token must start with 'bt1_'".to_owned())?;
    let payload = b64url_decode(body)?;
    let mut pos = 0usize;
    let suite_len = read_varint(&payload, &mut pos)? as usize;
    let suite_end = pos
        .checked_add(suite_len)
        .ok_or_else(|| "suite length overflow".to_owned())?;
    if suite_end > payload.len() {
        return Err("truncated suite in bt1_ token".to_owned());
    }
    let suite = std::str::from_utf8(&payload[pos..suite_end])
        .map_err(|_| "non-UTF-8 suite in bt1_ token".to_owned())?
        .to_owned();
    pos = suite_end;
    let count = read_varint(&payload, &mut pos)? as usize;
    // Bound pre-allocation by remaining bytes (each varint is >= 1 byte).
    if count > payload.len() - pos {
        return Err("draw count exceeds bt1_ token payload".to_owned());
    }
    let mut draws = Vec::with_capacity(count);
    for _ in 0..count {
        draws.push(read_varint(&payload, &mut pos)?);
    }
    if pos != payload.len() {
        return Err("trailing bytes in bt1_ token".to_owned());
    }
    Ok(ReplayToken { suite, draws })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_round_trips_and_rejects_corruption() {
        let draws = vec![0, 1, 127, 128, 65_535, u64::MAX / 2, u64::MAX];
        let tok = encode_token("my_suite", &draws);
        assert!(tok.starts_with("bt1_"));
        let decoded = decode_token(&tok).expect("decode");
        assert_eq!(decoded.suite, "my_suite");
        assert_eq!(decoded.draws, draws);

        assert!(decode_token("bad_prefix").is_err());
        assert!(decode_token("bt1_!!!").is_err());
        assert!(decode_token(&tok[..tok.len() - 1]).is_err());
        // Non-canonical varint (trailing 0x00 continuation) rejected.
        assert!(decode_token("bt1_AAGAAA").is_err());
        // Trailing bytes rejected.
        let mut raw = b64url_decode(tok.strip_prefix("bt1_").unwrap()).unwrap();
        raw.push(0x00);
        let with_trailing = format!("bt1_{}", b64url_encode(&raw));
        assert!(decode_token(&with_trailing).is_err());
        // Overlong varint (> 64 bits) rejected.
        let overflow_payload = [
            0u8, 1, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x02,
        ];
        assert!(decode_token(&format!("bt1_{}", b64url_encode(&overflow_payload))).is_err());
    }

    #[test]
    fn int_span_is_an_exact_bijection_across_all_small_ranges_and_extremes() {
        // Exhaustively verify all 78 ranges `-6 <= lo < hi <= 6` are exact bijections!
        for lo in -6i64..=6 {
            for hi in (lo + 1)..=6 {
                let width = (hi - lo) as u64 + 1;
                let mut seen = std::collections::BTreeSet::new();
                for off in 0..width {
                    let mut t = Tape::replaying_strict(vec![off]);
                    let v = t.int_span(lo, hi);
                    assert!(
                        (lo..=hi).contains(&v),
                        "int_span({lo}, {hi}) off={off} out of range: {v}"
                    );
                    assert_eq!(t.check_exact(), None);
                    assert!(
                        seen.insert(v),
                        "int_span({lo}, {hi}) duplicated {v} at off={off}"
                    );
                }
                assert_eq!(
                    seen.len() as u64,
                    width,
                    "int_span({lo}, {hi}) missed values: got {seen:?}"
                );
            }
        }

        // Extremes around i64::MIN / i64::MAX must never overflow in debug builds.
        for &(lo, hi) in &[
            (i64::MIN, 1),
            (i64::MIN, 0),
            (i64::MIN, i64::MAX),
            (-1, i64::MAX),
            (i64::MIN, i64::MIN + 5),
            (i64::MAX - 5, i64::MAX),
        ] {
            let span = hi.cast_unsigned().wrapping_sub(lo.cast_unsigned());
            for off in [0u64, 1, 2, span.saturating_sub(1), span] {
                let mut t = Tape::replaying_strict(vec![off]);
                let v = t.int_span(lo, hi);
                assert!(
                    (lo..=hi).contains(&v),
                    "extreme ({lo}, {hi}) off={off} -> {v}"
                );
            }
        }
    }

    #[test]
    fn strict_replay_detects_width_eof_and_trailing_drift() {
        let mut t = Tape::replaying_strict(vec![5, 1]);
        assert_eq!(t.pick(3), 0); // 5 >= 3 -> drift at 0 width 3
        assert_eq!(t.drift(), Some(Drift { at: 0, width: 3 }));
        assert!(t.check_exact().is_some());

        let mut eof = Tape::replaying_strict(vec![1]);
        assert_eq!(eof.pick(4), 1);
        assert_eq!(eof.pick(4), 0);
        assert_eq!(eof.drift(), Some(Drift { at: 1, width: 0 }));

        let mut unread = Tape::replaying_strict(vec![1, 2]);
        assert_eq!(unread.pick(4), 1);
        assert!(unread.check_exact().unwrap().contains("holds 2 draws"));

        let mut exact = Tape::replaying_strict(vec![1, 2]);
        assert_eq!(exact.pick(4), 1);
        assert_eq!(exact.pick(4), 2);
        assert_eq!(exact.check_exact(), None);
    }

    #[test]
    fn zeros_tape_and_int_span_pick_simplest_values() {
        let mut z = Tape::zeros();
        assert!(!z.bool());
        assert_eq!(z.uint_span(10, 50), 10);
        assert_eq!(z.int_span(-10, 10), 0);
        assert_eq!(z.int_span(5, 20), 5);
        assert_eq!(z.int_span(-20, -5), -5);
        assert_eq!(z.ascii(10), "");
    }
}

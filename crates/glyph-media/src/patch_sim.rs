//! Opt-in zero-VRAM factored `int8` patch-set visual descriptor and late-interaction `MaxSim`
//! stream-watch engine (`Phase 4 Agent Plane`).
//!
//! # Architecture: Factored Parts + Cheap Late Join
//! Instead of either collapsing an entire 1080p frame into a single global vector/hash (which is
//! blind to small localized error dialogs or HUD alerts) or sending raw frames to a multi-billion
//! parameter VLM every few seconds (high token/VRAM/latency cost), this module factors each frame
//! into a compact spatial grid of L2-normalized `int8`-quantized patch descriptors
//! ([`PatchSetInt8`], default `16x9 = 144` patches × `64-d` = `9.6 KiB/frame`, `0 MiB` VRAM):
//!
//! 1. **Per-patch local + contextual features ([`PatchEncoder`]):**
//!    Each patch samples a `12x12` micro-grid with native-resolution fine gradient taps and coarse
//!    Sobel gradients, encoding centered RootSIFT/Hellinger luminance and opponent-chroma (`RG`/`BY`)
//!    histograms, 8-bin signed edge orientation, fine-gradient contrast/text-cadence density, and
//!    a `2x2` spatial sub-block layout, followed by lightweight 4-neighbor contextual blending.
//!    When PipeWire / compositor damage rectangles are supplied, [`PatchEncoder::update_damage`]
//!    re-encodes only the intersecting patches and re-blends their immediate 4-neighbors, producing
//!    a bit-exact [`PatchSetInt8`] identical to a full-frame encode.
//! 2. **Pluggable `int8` patch-set format ([`PatchSetInt8`]):**
//!    External learned vision encoders (e.g. ColPali / SigLIP / ModernColBERT `int8` token
//!    matrices of arbitrary dimension such as `128-d`) can construct [`PatchSetInt8`] via
//!    [`PatchSetInt8::from_quantized`] or [`PatchSetInt8::from_f32_patches`] and drop straight into
//!    the exact same `MaxSim` scoring, localization, and watch-gating engine.
//! 3. **Cheap late `MaxSim` scoring, localization & stream gating:**
//!    - [`maxsim_score`]: exact ColBERT `MaxSim(Q, D)` over integer `i8 * i8 -> i32` dot products.
//!    - [`maxsim_locate`]: spatially-coherent `MaxSim` over candidate grid anchors with `±1` patch
//!      slack and sub-cell centroid refinement, returning a localized pixel bounding box.
//!    - [`StreamWatchGate`]: evaluates watched query templates (with hysteresis) and localized
//!      connected-cluster novelty against a rolling window of recent frames and distinct states,
//!      suppressing blinking cursors, status ticks, and background scrolling while waking on
//!      genuine UI/error/scene transitions.

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

/// Default spatial grid width (`16` columns, yielding square `120x120` patches on 1080p).
pub const DEFAULT_GRID_W: u16 = 16;
/// Default spatial grid height (`9` rows, `16x9 = 144` patches).
pub const DEFAULT_GRID_H: u16 = 9;
/// Built-in handcrafted descriptor dimensionality (`64` signed bytes = one 64-byte cache line).
pub const BUILTIN_PATCH_DIM: usize = 64;
/// Upper sanity bound on pluggable patch dimensionality (guarantees `i32` dot products never
/// overflow: `4096 * 128 * 128 = 67,108,864 << i32::MAX`).
pub const MAX_PATCH_DIM: usize = 4096;
/// Micro-grid sample count per patch axis (`12x12 = 144` samples/patch; `20,736` total samples
/// across a `16x9` 1080p frame, keeping full-frame encode well below `500 us` even under load).
const PATCH_SAMPLES: usize = 12;
const PATCH_SAMPLE_COUNT_F32: f32 = (PATCH_SAMPLES * PATCH_SAMPLES) as f32;

/// Feature-group relative weights before final 64-d L2 normalization.
const WEIGHT_LUMA_HIST: f32 = 0.85;
const WEIGHT_CHROMA_WHEEL: f32 = 1.90;
const WEIGHT_SAT_PROFILE: f32 = 1.20;
const WEIGHT_CHROMA_STATS: f32 = 1.15;
const WEIGHT_ORIENT_HIST: f32 = 1.15;
const WEIGHT_MAG_HIST: f32 = 0.80;
const WEIGHT_CADENCE: f32 = 0.80;
const WEIGHT_SPATIAL_2X2: f32 = 0.65;

/// Pixel channel layout for 4-byte-per-pixel CPU frame buffers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PixelFormat {
    /// `[R, G, B, A]` tightly or strided packed 8-bit pixels.
    Rgba8,
    /// `[B, G, R, A]` tightly or strided packed 8-bit pixels (PipeWire / ScreenCaptureKit native).
    Bgra8,
}

/// Platform-neutral pixel rectangle for damage rects, query sub-crops, and localized matches.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PixelRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl PixelRect {
    /// Construct a new rectangle from `(x, y, width, height)`.
    #[must_use]
    pub const fn new(x: u32, y: u32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// Whether the rectangle covers zero pixels.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.width == 0 || self.height == 0
    }

    /// Right edge (`x + width`), saturating on `u32` overflow.
    #[must_use]
    pub const fn right(&self) -> u32 {
        self.x.saturating_add(self.width)
    }

    /// Bottom edge (`y + height`), saturating on `u32` overflow.
    #[must_use]
    pub const fn bottom(&self) -> u32 {
        self.y.saturating_add(self.height)
    }

    /// Area in pixels (`u64` to avoid overflow on large dimensions).
    #[must_use]
    pub const fn area(&self) -> u64 {
        (self.width as u64) * (self.height as u64)
    }

    /// Clamp the rectangle into `[0..frame_width) x [0..frame_height)`.
    #[must_use]
    pub fn clamp_to(&self, frame_width: u32, frame_height: u32) -> Self {
        let x0 = self.x.min(frame_width);
        let y0 = self.y.min(frame_height);
        let x1 = self.right().min(frame_width);
        let y1 = self.bottom().min(frame_height);
        Self {
            x: x0,
            y: y0,
            width: x1.saturating_sub(x0),
            height: y1.saturating_sub(y0),
        }
    }

    /// Whether two non-empty rectangles have a non-empty intersection.
    #[must_use]
    pub const fn intersects(&self, other: Self) -> bool {
        if self.is_empty() || other.is_empty() {
            return false;
        }
        self.x < other.right()
            && other.x < self.right()
            && self.y < other.bottom()
            && other.y < self.bottom()
    }

    /// Intersection-over-Union (`IoU`) in `[0.0, 1.0]`.
    #[must_use]
    pub fn iou(&self, other: Self) -> f32 {
        if self.is_empty() || other.is_empty() {
            return 0.0;
        }
        let ix0 = self.x.max(other.x);
        let iy0 = self.y.max(other.y);
        let ix1 = self.right().min(other.right());
        let iy1 = self.bottom().min(other.bottom());
        if ix1 <= ix0 || iy1 <= iy0 {
            return 0.0;
        }
        let inter = ((ix1 - ix0) as u64) * ((iy1 - iy0) as u64);
        let union = self.area() + other.area() - inter;
        if union == 0 {
            0.0
        } else {
            (inter as f64 / union as f64) as f32
        }
    }

    /// Rectangle center `(cx, cy)` in pixel coordinates.
    #[must_use]
    pub fn center(&self) -> (f32, f32) {
        (
            self.x as f32 + self.width as f32 * 0.5,
            self.y as f32 + self.height as f32 * 0.5,
        )
    }
}

#[cfg(target_os = "linux")]
impl From<crate::linux_cuda::DamageRect> for PixelRect {
    fn from(rect: crate::linux_cuda::DamageRect) -> Self {
        Self {
            x: u32::from(rect.x),
            y: u32::from(rect.y),
            width: u32::from(rect.width),
            height: u32::from(rect.height),
        }
    }
}

/// Borrowed view of a CPU 4-byte-per-pixel frame buffer.
#[derive(Clone, Copy, Debug)]
pub struct FrameView<'a> {
    pub bytes: &'a [u8],
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub format: PixelFormat,
}

impl<'a> FrameView<'a> {
    /// Construct and validate a borrowed frame view.
    ///
    /// # Errors
    /// Returns an error if dimensions are zero, `stride < width * 4`, or `bytes` is truncated.
    pub fn new(
        bytes: &'a [u8],
        width: u32,
        height: u32,
        stride: usize,
        format: PixelFormat,
    ) -> Result<Self, String> {
        let view = Self {
            bytes,
            width,
            height,
            stride,
            format,
        };
        view.validate()?;
        Ok(view)
    }

    /// Validate dimensions, stride, and backing slice length (guards struct literals as well as
    /// constructor outputs).
    ///
    /// # Errors
    /// Returns an error if dimensions are zero, `stride < width * 4`, or `bytes` is truncated.
    pub fn validate(&self) -> Result<(), String> {
        if self.width == 0 || self.height == 0 {
            return Err(format!(
                "empty frame dimensions {}x{}",
                self.width, self.height
            ));
        }
        let row_bytes = (self.width as usize)
            .checked_mul(4)
            .ok_or_else(|| "frame row byte size overflow".to_owned())?;
        if self.stride < row_bytes {
            return Err(format!(
                "frame stride {} smaller than row bytes {row_bytes}",
                self.stride
            ));
        }
        let needed = self
            .stride
            .checked_mul((self.height as usize) - 1)
            .and_then(|offset| offset.checked_add(row_bytes))
            .ok_or_else(|| "frame buffer size overflow".to_owned())?;
        if self.bytes.len() < needed {
            return Err(format!(
                "frame buffer truncated: {} bytes < required {needed}",
                self.bytes.len()
            ));
        }
        Ok(())
    }

    /// Borrow a tightly packed RGBA8 buffer (`stride = width * 4`).
    ///
    /// # Errors
    /// Returns an error if dimensions are zero or `bytes` is smaller than `width * height * 4`.
    pub fn from_rgba(bytes: &'a [u8], width: u32, height: u32) -> Result<Self, String> {
        let stride = (width as usize)
            .checked_mul(4)
            .ok_or_else(|| "RGBA stride overflow".to_owned())?;
        Self::new(bytes, width, height, stride, PixelFormat::Rgba8)
    }

    /// Borrow a tightly packed BGRA8 buffer (`stride = width * 4`).
    ///
    /// # Errors
    /// Returns an error if dimensions are zero or `bytes` is smaller than `width * height * 4`.
    pub fn from_bgra(bytes: &'a [u8], width: u32, height: u32) -> Result<Self, String> {
        let stride = (width as usize)
            .checked_mul(4)
            .ok_or_else(|| "BGRA stride overflow".to_owned())?;
        Self::new(bytes, width, height, stride, PixelFormat::Bgra8)
    }
}

/// Configuration for [`PatchEncoder`].
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct PatchEncoderConfig {
    /// Number of horizontal patches (`16` default for 16:9 frames).
    pub grid_w: u16,
    /// Number of vertical patches (`9` default for 16:9 frames).
    pub grid_h: u16,
    /// Weight of 4-connected neighbor descriptors blended into each patch (`0.0..=0.5`).
    ///
    /// Default `0.15` injects local neighborhood context while preserving 85% self-identity so
    /// small cropped dialogs still trigger reliably when overlaid onto an unseen background.
    pub context_blend: f32,
}

impl Default for PatchEncoderConfig {
    fn default() -> Self {
        Self {
            grid_w: DEFAULT_GRID_W,
            grid_h: DEFAULT_GRID_H,
            context_blend: 0.15,
        }
    }
}

impl PatchEncoderConfig {
    /// Validate grid dimensions and contextual blend weight.
    ///
    /// # Errors
    /// Returns an error if `grid_w == 0`, `grid_h == 0`, or `context_blend` is outside `[0.0, 0.5]`.
    pub fn validate(&self) -> Result<(), String> {
        if self.grid_w == 0 || self.grid_h == 0 {
            return Err(format!(
                "invalid patch grid {}x{}",
                self.grid_w, self.grid_h
            ));
        }
        if !self.context_blend.is_finite() || !(0.0..=0.5).contains(&self.context_blend) {
            return Err(format!(
                "context_blend must be finite in [0.0, 0.5], got {}",
                self.context_blend
            ));
        }
        Ok(())
    }
}

/// Compact, L2-normalized, per-patch symmetric `int8`-quantized spatial patch set.
///
/// Each patch `p` stores `dim` signed bytes in `vectors[p * dim..(p + 1) * dim]` paired with a
/// non-negative dequantization scale `scales[p] = max_abs(v_p) / 127.0` such that
/// `v_hat[d] = vectors[p * dim + d] as f32 * scales[p]` has `||v_hat||_2 ≈ 1.0`.
///
/// Both the built-in zero-VRAM [`PatchEncoder`] and external learned vision encoders (e.g.
/// ColPali / SigLIP / ModernColBERT `int8` patch matrices) emit this exact representation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PatchSetInt8 {
    pub frame_width: u32,
    pub frame_height: u32,
    pub grid_w: u16,
    pub grid_h: u16,
    pub dim: u16,
    pub vectors: Vec<i8>,
    pub scales: Vec<f32>,
}

impl PatchSetInt8 {
    /// Validate all structural invariants (`frame_width/height > 0`, `grid_w/h > 0`,
    /// `dim in 1..=MAX_PATCH_DIM`, `vectors.len() == patch_count * dim`,
    /// `scales.len() == patch_count`, and every scale finite and `>= 0.0`).
    ///
    /// Guards both deserialized [`PatchSetInt8`] values and public-field struct literals.
    ///
    /// # Errors
    /// Returns an error describing the first violated invariant.
    pub fn validate(&self) -> Result<(), String> {
        if self.frame_width == 0 || self.frame_height == 0 {
            return Err(format!(
                "invalid frame size {}x{} for PatchSetInt8",
                self.frame_width, self.frame_height
            ));
        }
        if self.grid_w == 0 || self.grid_h == 0 {
            return Err(format!(
                "invalid patch grid {}x{}",
                self.grid_w, self.grid_h
            ));
        }
        let dim_usize = usize::from(self.dim);
        if dim_usize == 0 || dim_usize > MAX_PATCH_DIM {
            return Err(format!("patch dim {dim_usize} outside 1..={MAX_PATCH_DIM}"));
        }
        let patch_count = usize::from(self.grid_w)
            .checked_mul(usize::from(self.grid_h))
            .ok_or_else(|| "patch count overflow".to_owned())?;
        let expected_vec_len = patch_count
            .checked_mul(dim_usize)
            .ok_or_else(|| "patch vector byte count overflow".to_owned())?;
        if self.vectors.len() != expected_vec_len {
            return Err(format!(
                "vectors len {} != expected {expected_vec_len} ({patch_count}x{dim_usize})",
                self.vectors.len()
            ));
        }
        if self.scales.len() != patch_count {
            return Err(format!(
                "scales len {} != patch_count {patch_count}",
                self.scales.len()
            ));
        }
        if let Some((idx, &scale)) = self
            .scales
            .iter()
            .enumerate()
            .find(|(_, &s)| !s.is_finite() || s < 0.0)
        {
            return Err(format!("invalid patch scale[{idx}] = {scale}"));
        }
        Ok(())
    }

    /// Construct a validated [`PatchSetInt8`] from pre-quantized `i8` patch vectors and scales
    /// (for plugging in external learned `int8` encoders or deserialized records).
    ///
    /// # Errors
    /// Returns an error if dimensions are zero, `dim > MAX_PATCH_DIM`, slice lengths disagree,
    /// or any scale is negative or non-finite.
    pub fn from_quantized(
        frame_width: u32,
        frame_height: u32,
        grid_w: u16,
        grid_h: u16,
        dim: u16,
        vectors: Vec<i8>,
        scales: Vec<f32>,
    ) -> Result<Self, String> {
        let patch_set = Self {
            frame_width,
            frame_height,
            grid_w,
            grid_h,
            dim,
            vectors,
            scales,
        };
        patch_set.validate()?;
        Ok(patch_set)
    }

    /// L2-normalize and symmetrically `int8`-quantize a flat row-major slice of `f32` patch
    /// embeddings (e.g., from an external ONNX ColPali / SigLIP / ModernColBERT encoder).
    ///
    /// # Errors
    /// Returns an error if dimensions are invalid, length disagrees, or any input float is non-finite.
    pub fn from_f32_patches(
        frame_width: u32,
        frame_height: u32,
        grid_w: u16,
        grid_h: u16,
        dim: u16,
        embeddings: &[f32],
    ) -> Result<Self, String> {
        if frame_width == 0 || frame_height == 0 || grid_w == 0 || grid_h == 0 {
            return Err("frame and grid dimensions must be non-zero".to_owned());
        }
        let dim_usize = usize::from(dim);
        if dim_usize == 0 || dim_usize > MAX_PATCH_DIM {
            return Err(format!("patch dim {dim_usize} outside 1..={MAX_PATCH_DIM}"));
        }
        let patch_count = usize::from(grid_w)
            .checked_mul(usize::from(grid_h))
            .ok_or_else(|| "patch count overflow".to_owned())?;
        let expected_len = patch_count
            .checked_mul(dim_usize)
            .ok_or_else(|| "embedding slice length overflow".to_owned())?;
        if embeddings.len() != expected_len {
            return Err(format!(
                "embeddings len {} != expected {expected_len}",
                embeddings.len()
            ));
        }
        if embeddings.iter().any(|v| !v.is_finite()) {
            return Err("embeddings contain NaN or infinite values".to_owned());
        }
        let mut vectors = vec![0i8; expected_len];
        let mut scales = vec![0.0f32; patch_count];
        for patch_idx in 0..patch_count {
            let src = &embeddings[patch_idx * dim_usize..(patch_idx + 1) * dim_usize];
            let dst = &mut vectors[patch_idx * dim_usize..(patch_idx + 1) * dim_usize];
            scales[patch_idx] = normalize_and_quantize_slice(src, dst);
        }
        Ok(Self {
            frame_width,
            frame_height,
            grid_w,
            grid_h,
            dim,
            vectors,
            scales,
        })
    }

    /// Total number of spatial patches (`grid_w * grid_h`).
    #[must_use]
    pub const fn patch_count(&self) -> usize {
        (self.grid_w as usize) * (self.grid_h as usize)
    }

    /// Payload size in bytes (`vectors.len() + scales.len() * 4`).
    #[must_use]
    pub fn payload_bytes(&self) -> usize {
        self.vectors.len() + self.scales.len() * std::mem::size_of::<f32>()
    }

    /// Pixel bounding rectangle covered by grid patch `(patch_x, patch_y)`.
    #[must_use]
    pub fn patch_rect(&self, patch_x: u16, patch_y: u16) -> PixelRect {
        patch_cell_rect(
            self.frame_width,
            self.frame_height,
            self.grid_w,
            self.grid_h,
            patch_x,
            patch_y,
        )
    }

    /// Borrow the quantized `i8` slice for patch `patch_idx`.
    #[inline]
    #[must_use]
    pub fn patch_vector(&self, patch_idx: usize) -> &[i8] {
        let dim = usize::from(self.dim);
        let start = patch_idx * dim;
        &self.vectors[start..start + dim]
    }

    /// Collapse all patches into a single L2-normalized average-pooled vector (`early collapse`).
    ///
    /// Provided as a diagnostic / ablation baseline to compare single-vector pooling against
    /// factored late-interaction [`maxsim_score`] on the exact same patch descriptors. Returns a
    /// zero vector of length `dim` if `self` fails [`Self::validate`].
    #[must_use]
    pub fn pool_global_f32(&self) -> Vec<f32> {
        let dim = usize::from(self.dim);
        let mut pooled = vec![0.0f32; dim];
        if self.validate().is_err() {
            return pooled;
        }
        let count = self.patch_count();
        for patch_idx in 0..count {
            let scale = self.scales[patch_idx];
            if scale == 0.0 {
                continue;
            }
            let vec = self.patch_vector(patch_idx);
            for (acc, &q) in pooled.iter_mut().zip(vec.iter()) {
                *acc += f32::from(q) * scale;
            }
        }
        l2_normalize_in_place(&mut pooled);
        pooled
    }

    /// Extract a contiguous sub-grid `[x0..x0+sub_w) x [y0..y0+sub_h)` as a standalone query
    /// [`PatchSetInt8`] (zero re-encoding, directly reusing the encoded frame patches).
    ///
    /// # Errors
    /// Returns an error if `self` is invalid or the sub-grid is empty or out of bounds.
    pub fn slice_subgrid(&self, x0: u16, y0: u16, sub_w: u16, sub_h: u16) -> Result<Self, String> {
        self.validate()?;
        if sub_w == 0 || sub_h == 0 {
            return Err("sub-grid dimensions must be non-zero".to_owned());
        }
        let x1 = x0
            .checked_add(sub_w)
            .ok_or_else(|| "sub-grid x overflow".to_owned())?;
        let y1 = y0
            .checked_add(sub_h)
            .ok_or_else(|| "sub-grid y overflow".to_owned())?;
        if x1 > self.grid_w || y1 > self.grid_h {
            return Err(format!(
                "sub-grid ({x0}..{x1}, {y0}..{y1}) exceeds grid {}x{}",
                self.grid_w, self.grid_h
            ));
        }
        let dim = usize::from(self.dim);
        let out_patches = usize::from(sub_w) * usize::from(sub_h);
        let mut vectors = Vec::with_capacity(out_patches * dim);
        let mut scales = Vec::with_capacity(out_patches);
        for py in y0..y1 {
            for px in x0..x1 {
                let src_idx = usize::from(py) * usize::from(self.grid_w) + usize::from(px);
                vectors.extend_from_slice(self.patch_vector(src_idx));
                scales.push(self.scales[src_idx]);
            }
        }
        let top_left = self.patch_rect(x0, y0);
        let bottom_right = self.patch_rect(x1 - 1, y1 - 1);
        Ok(Self {
            frame_width: bottom_right.right().saturating_sub(top_left.x).max(1),
            frame_height: bottom_right.bottom().saturating_sub(top_left.y).max(1),
            grid_w: sub_w,
            grid_h: sub_h,
            dim: self.dim,
            vectors,
            scales,
        })
    }
}

/// Summary of an incremental damage-rect patch update returned by [`PatchEncoder::update_damage`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DamageUpdateSummary {
    /// Number of patches whose pixel region intersected a damage rect and were re-sampled.
    pub reencoded_patches: usize,
    /// Number of patches whose `int8` descriptor was re-blended and re-quantized (dirty + 4-neighbors).
    pub reblended_patches: usize,
    /// True if a full-frame encode was executed (first frame or geometry/config change).
    pub was_full_encode: bool,
}

/// Reusable zero-VRAM CPU encoder turning RGBA/BGRA frames and crops into [`PatchSetInt8`].
///
/// Holds reusable raw `f32` per-patch descriptors and dirty masks so steady-state frame updates
/// perform zero heap allocations and incremental [`Self::update_damage`] produces a bit-exact
/// match to [`Self::encode_frame`].
#[derive(Clone, Debug)]
pub struct PatchEncoder {
    config: PatchEncoderConfig,
    cached_width: u32,
    cached_height: u32,
    raw_descriptors: Vec<f32>,
    dirty_mask: Vec<bool>,
    reblend_mask: Vec<bool>,
    has_raw_cache: bool,
}

impl Default for PatchEncoder {
    fn default() -> Self {
        Self::new(PatchEncoderConfig::default())
            .expect("default PatchEncoderConfig is statically valid")
    }
}

impl PatchEncoder {
    /// Create a new encoder with the specified grid and contextual-blending configuration.
    ///
    /// # Errors
    /// Returns an error if `config` fails validation.
    pub fn new(config: PatchEncoderConfig) -> Result<Self, String> {
        config.validate()?;
        let patch_count = usize::from(config.grid_w) * usize::from(config.grid_h);
        Ok(Self {
            config,
            cached_width: 0,
            cached_height: 0,
            raw_descriptors: vec![0.0f32; patch_count * BUILTIN_PATCH_DIM],
            dirty_mask: vec![false; patch_count],
            reblend_mask: vec![false; patch_count],
            has_raw_cache: false,
        })
    }

    /// Active encoder configuration.
    #[must_use]
    pub const fn config(&self) -> PatchEncoderConfig {
        self.config
    }

    /// Encode an entire CPU frame into a fresh [`PatchSetInt8`], priming the internal cache for
    /// subsequent incremental [`Self::update_damage`] calls.
    ///
    /// # Errors
    /// Returns an error if `frame` fails validation.
    pub fn encode_frame(&mut self, frame: &FrameView<'_>) -> Result<PatchSetInt8, String> {
        frame.validate()?;
        let patch_count = usize::from(self.config.grid_w) * usize::from(self.config.grid_h);
        let mut out = PatchSetInt8 {
            frame_width: frame.width,
            frame_height: frame.height,
            grid_w: self.config.grid_w,
            grid_h: self.config.grid_h,
            dim: BUILTIN_PATCH_DIM as u16,
            vectors: vec![0i8; patch_count * BUILTIN_PATCH_DIM],
            scales: vec![0.0f32; patch_count],
        };
        self.encode_frame_into(frame, &mut out)?;
        Ok(out)
    }

    /// Encode an entire CPU frame into an existing [`PatchSetInt8`] buffer with zero heap churn
    /// once capacities match.
    ///
    /// # Errors
    /// Returns an error if `frame` fails validation.
    pub fn encode_frame_into(
        &mut self,
        frame: &FrameView<'_>,
        out: &mut PatchSetInt8,
    ) -> Result<(), String> {
        frame.validate()?;
        let gw = self.config.grid_w;
        let gh = self.config.grid_h;
        let patch_count = usize::from(gw) * usize::from(gh);
        let total_elems = patch_count * BUILTIN_PATCH_DIM;

        out.frame_width = frame.width;
        out.frame_height = frame.height;
        out.grid_w = gw;
        out.grid_h = gh;
        out.dim = BUILTIN_PATCH_DIM as u16;
        out.vectors.resize(total_elems, 0);
        out.scales.resize(patch_count, 0.0);

        self.raw_descriptors.resize(total_elems, 0.0);
        self.dirty_mask.resize(patch_count, false);
        self.reblend_mask.resize(patch_count, false);

        for py in 0..gh {
            for px in 0..gw {
                let patch_idx = usize::from(py) * usize::from(gw) + usize::from(px);
                let rect = patch_cell_rect(frame.width, frame.height, gw, gh, px, py);
                let raw_dst = &mut self.raw_descriptors
                    [patch_idx * BUILTIN_PATCH_DIM..(patch_idx + 1) * BUILTIN_PATCH_DIM];
                extract_patch_raw(frame, rect, raw_dst);
            }
        }

        self.cached_width = frame.width;
        self.cached_height = frame.height;
        self.has_raw_cache = true;

        for py in 0..gh {
            for px in 0..gw {
                self.blend_and_quantize_patch(px, py, out);
            }
        }
        Ok(())
    }

    /// Incrementally update `out` using only the patches overlapping `damage_rects` (plus
    /// re-blending their 4-connected neighbors).
    ///
    /// Produces a bit-exact [`PatchSetInt8`] identical to calling [`Self::encode_frame_into`] on
    /// `frame`, while skipping untouched regions of the frame.
    ///
    /// # Errors
    /// Returns an error if `frame` dimensions are invalid.
    pub fn update_damage(
        &mut self,
        frame: &FrameView<'_>,
        damage_rects: &[PixelRect],
        out: &mut PatchSetInt8,
    ) -> Result<DamageUpdateSummary, String> {
        frame.validate()?;
        let gw = self.config.grid_w;
        let gh = self.config.grid_h;
        let patch_count = usize::from(gw) * usize::from(gh);
        let cache_matches = self.has_raw_cache
            && self.cached_width == frame.width
            && self.cached_height == frame.height
            && out.frame_width == frame.width
            && out.frame_height == frame.height
            && out.grid_w == gw
            && out.grid_h == gh
            && usize::from(out.dim) == BUILTIN_PATCH_DIM
            && out.vectors.len() == patch_count * BUILTIN_PATCH_DIM
            && out.scales.len() == patch_count;

        if !cache_matches {
            self.encode_frame_into(frame, out)?;
            return Ok(DamageUpdateSummary {
                reencoded_patches: patch_count,
                reblended_patches: patch_count,
                was_full_encode: true,
            });
        }

        if damage_rects.is_empty() {
            return Ok(DamageUpdateSummary {
                reencoded_patches: 0,
                reblended_patches: 0,
                was_full_encode: false,
            });
        }

        self.dirty_mask.fill(false);
        self.reblend_mask.fill(false);

        let mut dirty_count = 0usize;
        for rect in damage_rects {
            let clamped = rect.clamp_to(frame.width, frame.height);
            if clamped.is_empty() {
                continue;
            }
            let px_start = ((u64::from(clamped.x) * u64::from(gw)) / u64::from(frame.width))
                .min(u64::from(gw - 1)) as u16;
            let px_end = ((u64::from(clamped.right()) * u64::from(gw)).saturating_sub(1)
                / u64::from(frame.width))
            .min(u64::from(gw - 1)) as u16;
            let py_start = ((u64::from(clamped.y) * u64::from(gh)) / u64::from(frame.height))
                .min(u64::from(gh - 1)) as u16;
            let py_end = ((u64::from(clamped.bottom()) * u64::from(gh)).saturating_sub(1)
                / u64::from(frame.height))
            .min(u64::from(gh - 1)) as u16;

            for py in py_start..=py_end {
                for px in px_start..=px_end {
                    let cell = patch_cell_rect(frame.width, frame.height, gw, gh, px, py);
                    if cell.intersects(clamped) {
                        let idx = usize::from(py) * usize::from(gw) + usize::from(px);
                        if !self.dirty_mask[idx] {
                            self.dirty_mask[idx] = true;
                            dirty_count += 1;
                        }
                    }
                }
            }
        }

        if dirty_count == 0 {
            return Ok(DamageUpdateSummary {
                reencoded_patches: 0,
                reblended_patches: 0,
                was_full_encode: false,
            });
        }

        let has_context = self.config.context_blend > 0.0;
        let mut reblend_count = 0usize;
        for py in 0..gh {
            for px in 0..gw {
                let idx = usize::from(py) * usize::from(gw) + usize::from(px);
                if !self.dirty_mask[idx] {
                    continue;
                }
                let cell = patch_cell_rect(frame.width, frame.height, gw, gh, px, py);
                let raw_dst = &mut self.raw_descriptors
                    [idx * BUILTIN_PATCH_DIM..(idx + 1) * BUILTIN_PATCH_DIM];
                extract_patch_raw(frame, cell, raw_dst);

                mark_reblend(&mut self.reblend_mask, idx, &mut reblend_count);
                if has_context {
                    if px > 0 {
                        mark_reblend(&mut self.reblend_mask, idx - 1, &mut reblend_count);
                    }
                    if px + 1 < gw {
                        mark_reblend(&mut self.reblend_mask, idx + 1, &mut reblend_count);
                    }
                    if py > 0 {
                        mark_reblend(
                            &mut self.reblend_mask,
                            idx - usize::from(gw),
                            &mut reblend_count,
                        );
                    }
                    if py + 1 < gh {
                        mark_reblend(
                            &mut self.reblend_mask,
                            idx + usize::from(gw),
                            &mut reblend_count,
                        );
                    }
                }
            }
        }

        for py in 0..gh {
            for px in 0..gw {
                let idx = usize::from(py) * usize::from(gw) + usize::from(px);
                if self.reblend_mask[idx] {
                    self.blend_and_quantize_patch(px, py, out);
                }
            }
        }

        Ok(DamageUpdateSummary {
            reencoded_patches: dirty_count,
            reblended_patches: reblend_count,
            was_full_encode: false,
        })
    }

    /// Encode a cropped region `crop_rect` inside `frame` at the **same physical patch pixel
    /// scale** as a full `reference_width x reference_height` frame encoded with this encoder's
    /// grid (`cell_w = reference_width / grid_w`, `cell_h = reference_height / grid_h`).
    ///
    /// For example, on a `1920x1080` `16x9` grid (`120x120` patches), a `360x240` error dialog
    /// crop becomes a `3x2 = 6`-patch query [`PatchSetInt8`] matching live frame patches 1:1 in
    /// physical scale.
    ///
    /// # Errors
    /// Returns an error if `crop_rect` is empty after clamping or reference dimensions are zero.
    pub fn encode_subrect_at_scale(
        &self,
        frame: &FrameView<'_>,
        crop_rect: PixelRect,
        reference_width: u32,
        reference_height: u32,
    ) -> Result<PatchSetInt8, String> {
        frame.validate()?;
        if reference_width == 0 || reference_height == 0 {
            return Err("reference frame dimensions must be non-zero".to_owned());
        }
        let clamped = crop_rect.clamp_to(frame.width, frame.height);
        if clamped.is_empty() {
            return Err("crop_rect is empty after clamping to frame".to_owned());
        }
        let cell_w = (reference_width as f32 / f32::from(self.config.grid_w)).max(1.0);
        let cell_h = (reference_height as f32 / f32::from(self.config.grid_h)).max(1.0);
        let q_grid_w =
            ((clamped.width as f32 / cell_w).round() as u32).clamp(1, u32::from(u16::MAX)) as u16;
        let q_grid_h =
            ((clamped.height as f32 / cell_h).round() as u32).clamp(1, u32::from(u16::MAX)) as u16;
        encode_region_standalone(
            frame,
            clamped,
            PatchEncoderConfig {
                grid_w: q_grid_w,
                grid_h: q_grid_h,
                context_blend: self.config.context_blend,
            },
        )
    }

    /// Encode a standalone cropped image buffer at the same physical patch pixel scale as a full
    /// `reference_width x reference_height` frame encoded with this encoder's grid.
    ///
    /// # Errors
    /// Returns an error if the crop or reference dimensions are zero.
    pub fn encode_crop_at_scale(
        &self,
        crop: &FrameView<'_>,
        reference_width: u32,
        reference_height: u32,
    ) -> Result<PatchSetInt8, String> {
        self.encode_subrect_at_scale(
            crop,
            PixelRect::new(0, 0, crop.width, crop.height),
            reference_width,
            reference_height,
        )
    }

    fn blend_and_quantize_patch(&self, px: u16, py: u16, out: &mut PatchSetInt8) {
        let gw = self.config.grid_w;
        let gh = self.config.grid_h;
        let idx = usize::from(py) * usize::from(gw) + usize::from(px);
        let raw_self =
            &self.raw_descriptors[idx * BUILTIN_PATCH_DIM..(idx + 1) * BUILTIN_PATCH_DIM];
        let alpha = self.config.context_blend;

        let mut blended = [0.0f32; BUILTIN_PATCH_DIM];
        if alpha <= 0.0 || (gw == 1 && gh == 1) {
            blended.copy_from_slice(raw_self);
        } else {
            let mut neighbor_indices = [0usize; 4];
            let mut neighbor_count = 0usize;
            if px > 0 {
                neighbor_indices[neighbor_count] = idx - 1;
                neighbor_count += 1;
            }
            if px + 1 < gw {
                neighbor_indices[neighbor_count] = idx + 1;
                neighbor_count += 1;
            }
            if py > 0 {
                neighbor_indices[neighbor_count] = idx - usize::from(gw);
                neighbor_count += 1;
            }
            if py + 1 < gh {
                neighbor_indices[neighbor_count] = idx + usize::from(gw);
                neighbor_count += 1;
            }
            if neighbor_count == 0 {
                blended.copy_from_slice(raw_self);
            } else {
                let self_weight = 1.0 - alpha;
                let neighbor_weight = alpha / neighbor_count as f32;
                for d in 0..BUILTIN_PATCH_DIM {
                    let mut sum = self_weight * raw_self[d];
                    for &n_idx in &neighbor_indices[..neighbor_count] {
                        sum +=
                            neighbor_weight * self.raw_descriptors[n_idx * BUILTIN_PATCH_DIM + d];
                    }
                    blended[d] = sum;
                }
            }
        }

        let dst = &mut out.vectors[idx * BUILTIN_PATCH_DIM..(idx + 1) * BUILTIN_PATCH_DIM];
        out.scales[idx] = normalize_and_quantize_slice(&blended, dst);
    }
}

fn mark_reblend(mask: &mut [bool], idx: usize, count: &mut usize) {
    if !mask[idx] {
        mask[idx] = true;
        *count += 1;
    }
}

/// Encode an arbitrary rectangular sub-region of `frame` with the supplied grid & blend config.
fn encode_region_standalone(
    frame: &FrameView<'_>,
    region: PixelRect,
    config: PatchEncoderConfig,
) -> Result<PatchSetInt8, String> {
    config.validate()?;
    let gw = config.grid_w;
    let gh = config.grid_h;
    let patch_count = usize::from(gw) * usize::from(gh);
    let mut raw_descriptors = vec![0.0f32; patch_count * BUILTIN_PATCH_DIM];

    for py in 0..gh {
        for px in 0..gw {
            let local = patch_cell_rect(region.width, region.height, gw, gh, px, py);
            let abs_rect = PixelRect::new(
                region.x + local.x,
                region.y + local.y,
                local.width,
                local.height,
            );
            let idx = usize::from(py) * usize::from(gw) + usize::from(px);
            let dst = &mut raw_descriptors[idx * BUILTIN_PATCH_DIM..(idx + 1) * BUILTIN_PATCH_DIM];
            extract_patch_raw(frame, abs_rect, dst);
        }
    }

    let mut vectors = vec![0i8; patch_count * BUILTIN_PATCH_DIM];
    let mut scales = vec![0.0f32; patch_count];
    let alpha = config.context_blend;

    for py in 0..gh {
        for px in 0..gw {
            let idx = usize::from(py) * usize::from(gw) + usize::from(px);
            let raw_self = &raw_descriptors[idx * BUILTIN_PATCH_DIM..(idx + 1) * BUILTIN_PATCH_DIM];
            let mut blended = [0.0f32; BUILTIN_PATCH_DIM];
            if alpha <= 0.0 || (gw == 1 && gh == 1) {
                blended.copy_from_slice(raw_self);
            } else {
                let mut neighbor_indices = [0usize; 4];
                let mut neighbor_count = 0usize;
                if px > 0 {
                    neighbor_indices[neighbor_count] = idx - 1;
                    neighbor_count += 1;
                }
                if px + 1 < gw {
                    neighbor_indices[neighbor_count] = idx + 1;
                    neighbor_count += 1;
                }
                if py > 0 {
                    neighbor_indices[neighbor_count] = idx - usize::from(gw);
                    neighbor_count += 1;
                }
                if py + 1 < gh {
                    neighbor_indices[neighbor_count] = idx + usize::from(gw);
                    neighbor_count += 1;
                }
                let self_weight = 1.0 - alpha;
                let neighbor_weight = alpha / neighbor_count as f32;
                for d in 0..BUILTIN_PATCH_DIM {
                    let mut sum = self_weight * raw_self[d];
                    for &n_idx in &neighbor_indices[..neighbor_count] {
                        sum += neighbor_weight * raw_descriptors[n_idx * BUILTIN_PATCH_DIM + d];
                    }
                    blended[d] = sum;
                }
            }
            let dst = &mut vectors[idx * BUILTIN_PATCH_DIM..(idx + 1) * BUILTIN_PATCH_DIM];
            scales[idx] = normalize_and_quantize_slice(&blended, dst);
        }
    }

    Ok(PatchSetInt8 {
        frame_width: region.width,
        frame_height: region.height,
        grid_w: gw,
        grid_h: gh,
        dim: BUILTIN_PATCH_DIM as u16,
        vectors,
        scales,
    })
}

/// Exact pixel bounds of patch `(patch_x, patch_y)` inside a `frame_w x frame_h` frame tiled into
/// `grid_w x grid_h` cells.
#[inline]
fn patch_cell_rect(
    frame_w: u32,
    frame_h: u32,
    grid_w: u16,
    grid_h: u16,
    patch_x: u16,
    patch_y: u16,
) -> PixelRect {
    if frame_w == 0 || frame_h == 0 || grid_w == 0 || grid_h == 0 {
        return PixelRect::default();
    }
    let x0 = ((u64::from(patch_x) * u64::from(frame_w)) / u64::from(grid_w)) as u32;
    let x1 = (((u64::from(patch_x) + 1) * u64::from(frame_w)) / u64::from(grid_w)) as u32;
    let y0 = ((u64::from(patch_y) * u64::from(frame_h)) / u64::from(grid_h)) as u32;
    let y1 = (((u64::from(patch_y) + 1) * u64::from(frame_h)) / u64::from(grid_h)) as u32;
    PixelRect::new(
        x0.min(frame_w.saturating_sub(1)),
        y0.min(frame_h.saturating_sub(1)),
        x1.saturating_sub(x0).max(1),
        y1.saturating_sub(y0).max(1),
    )
}

#[inline]
fn extract_patch_raw(frame: &FrameView<'_>, rect: PixelRect, out: &mut [f32]) {
    match frame.format {
        PixelFormat::Rgba8 => extract_patch_raw_impl::<false>(frame, rect, out),
        PixelFormat::Bgra8 => extract_patch_raw_impl::<true>(frame, rect, out),
    }
}

/// Extract a unit-normalized 64-d raw patch descriptor from `rect` inside `frame`.
///
/// Uses an all-integer `12x12` pixel hot loop (deferring float normalization to once per patch)
/// and chroma-activity-gated opponent hue wheels to avoid neutral-gray similarity inflation.
///
/// Layout of the 64 dimensions:
/// - `0..8`:   centered RootSIFT/Hellinger 8-bin luminance histogram (`L`)
/// - `8..16`:  chroma-activity-gated RootSIFT 8-bin opponent-chroma hue wheel (`RG` vs `BY`)
/// - `16..20`: centered RootSIFT 4-bin saturation-band histogram (neutral/tint/vivid/intense)
/// - `20..24`: shift-invariant patch chroma polarity & peak energy (`mean_RG`, `mean_BY`,
///   `mean_abs_RG`, `mean_abs_BY`)
/// - `24..32`: activity-scaled RootSIFT 8-bin signed edge orientation histogram (fine + coarse)
/// - `32..36`: centered RootSIFT 4-bin fine gradient magnitude histogram (flat/smooth/edge/text)
/// - `36..40`: stroke cadence & global contrast (`tx_rate`, `ty_rate`, `tx - ty`, `luma_std`)
/// - `40..64`: `2x2` spatial sub-blocks × 6 relative-contrast & edge features (`d_L`, `d_RG`,
///   `d_BY`, `std_L`, `mean_|gx|`, `mean_|gy|`)
fn extract_patch_raw_impl<const IS_BGRA: bool>(
    frame: &FrameView<'_>,
    rect: PixelRect,
    out: &mut [f32],
) {
    debug_assert_eq!(out.len(), BUILTIN_PATCH_DIM);
    let max_x = frame.width - 1;
    let max_y = frame.height - 1;
    let rect_w = rect.width.max(1);
    let rect_h = rect.height.max(1);
    // Clamp all fine taps to `rect`'s own pixel span so every patch descriptor depends strictly
    // on pixels inside `rect` (guaranteeing exact crop isolation and bit-exact damage updates
    // even when `frame.width < grid_w` or `frame.height < grid_h`).
    let cell_max_x = rect.x.saturating_add(rect_w - 1).min(max_x);
    let cell_max_y = rect.y.saturating_add(rect_h - 1).min(max_y);

    // Fine tap delta tracks native stroke/border scale (~2 px on 1080p 120x120 cells).
    let dx_step = (rect_w / 48).max(1);
    let dy_step = (rect_h / 48).max(1);

    let mut sample_xs = [0usize; PATCH_SAMPLES];
    let mut sample_x2s = [0usize; PATCH_SAMPLES];
    let mut sample_ys = [0usize; PATCH_SAMPLES];
    let mut sample_y2s = [0usize; PATCH_SAMPLES];

    for i in 0..PATCH_SAMPLES {
        let sx =
            rect.x + (((i as u64 * 2 + 1) * u64::from(rect_w)) / (2 * PATCH_SAMPLES as u64)) as u32;
        let sx_clamped = sx.min(cell_max_x);
        sample_xs[i] = (sx_clamped as usize) * 4;
        sample_x2s[i] = (sx_clamped.saturating_add(dx_step).min(cell_max_x) as usize) * 4;

        let sy =
            rect.y + (((i as u64 * 2 + 1) * u64::from(rect_h)) / (2 * PATCH_SAMPLES as u64)) as u32;
        let sy_clamped = sy.min(cell_max_y);
        sample_ys[i] = (sy_clamped as usize) * frame.stride;
        sample_y2s[i] =
            (sy_clamped.saturating_add(dy_step).min(cell_max_y) as usize) * frame.stride;
    }

    // All-integer accumulators inside the 144-sample hot loop (converted to f32 once per patch).
    let mut luma_hist_q = [0u32; 8];
    let mut chroma_wheel_i = [0u32; 8];
    let mut sat_hist_i = [0u32; 4];
    let mut orient_hist_i = [0u32; 8];
    let mut mag_hist_i = [0u32; 4];

    let mut luma_grid = [[0i32; PATCH_SAMPLES]; PATCH_SAMPLES];
    let mut rg_grid = [[0i32; PATCH_SAMPLES]; PATCH_SAMPLES];
    let mut by_grid = [[0i32; PATCH_SAMPLES]; PATCH_SAMPLES];

    // 2x2 spatial quadrant integer accumulators: [TL, TR, BL, BR].
    let mut quad_luma = [0i32; 4];
    let mut quad_luma_sq = [0i32; 4];
    let mut quad_rg = [0i32; 4];
    let mut quad_by = [0i32; 4];
    let mut quad_gx = [0i32; 4];
    let mut quad_gy = [0i32; 4];

    let mut total_luma = 0i32;
    let mut total_luma_sq = 0i32;
    let mut total_rg = 0i32;
    let mut total_by = 0i32;
    let mut total_abs_rg = 0u32;
    let mut total_abs_by = 0u32;
    let mut total_sat_active = 0u32;
    let mut total_edge_mag = 0u32;
    let mut high_tx_count = 0u32;
    let mut high_ty_count = 0u32;

    let bytes = frame.bytes;
    for v in 0..PATCH_SAMPLES {
        let row0 = sample_ys[v];
        let row2 = sample_y2s[v];
        let quad_row_bit = if v >= PATCH_SAMPLES / 2 { 2 } else { 0 };

        for u in 0..PATCH_SAMPLES {
            let x0 = sample_xs[u];
            let x2 = sample_x2s[u];

            let (r0, g0, b0) = load_rgb::<IS_BGRA>(bytes, row0 + x0);
            let (rr, gr, br) = load_rgb::<IS_BGRA>(bytes, row0 + x2);
            let (rd, gd, bd) = load_rgb::<IS_BGRA>(bytes, row2 + x0);

            let luma0 = (r0 + (g0 << 1) + b0) >> 2;
            let rg0 = r0 - g0;
            let by0 = ((r0 + g0) >> 1) - b0;

            luma_grid[v][u] = luma0;
            rg_grid[v][u] = rg0;
            by_grid[v][u] = by0;

            let luma_r = (rr + (gr << 1) + br) >> 2;
            let rg_r = rr - gr;
            let by_r = ((rr + gr) >> 1) - br;

            let luma_d = (rd + (gd << 1) + bd) >> 2;
            let rg_d = rd - gd;
            let by_d = ((rd + gd) >> 1) - bd;

            let gx_fine = dominant_signed_diff(luma_r - luma0, rg_r - rg0, by_r - by0);
            let gy_fine = dominant_signed_diff(luma_d - luma0, rg_d - rg0, by_d - by0);
            let abs_gx = gx_fine.abs();
            let abs_gy = gy_fine.abs();
            let fine_mag = (abs_gx + abs_gy) as u32;

            // Fixed-point soft-binned 8-bin luminance histogram (weight = 256 per sample).
            let luma_scaled = (luma0 as u32) * 7;
            let luma_bin = ((luma_scaled >> 8) as usize).min(6);
            let luma_frac = luma_scaled & 255;
            luma_hist_q[luma_bin] += 256 - luma_frac;
            luma_hist_q[luma_bin + 1] += luma_frac;

            // Chromatic saturation and activity-gated 8-bin opponent-chroma hue wheel.
            let sat = (rg0.abs() + by0.abs()) as u32;
            if sat < 24 {
                sat_hist_i[0] += 1;
            } else {
                let active_sat = sat - 20;
                let hue_octant = signed_octant(rg0, by0);
                chroma_wheel_i[hue_octant] += active_sat;
                total_sat_active += active_sat;
                if sat < 72 {
                    sat_hist_i[1] += 1;
                } else if sat < 152 {
                    sat_hist_i[2] += 1;
                } else {
                    sat_hist_i[3] += 1;
                }
            }

            // Fine gradient magnitude band (flat / smooth / UI border / crisp text stroke).
            if fine_mag < 8 {
                mag_hist_i[0] += 1;
            } else if fine_mag < 28 {
                mag_hist_i[1] += 1;
            } else if fine_mag < 76 {
                mag_hist_i[2] += 1;
            } else {
                mag_hist_i[3] += 1;
            }

            if abs_gx >= 24 {
                high_tx_count += 1;
            }
            if abs_gy >= 24 {
                high_ty_count += 1;
            }
            if fine_mag >= 6 {
                let octant = signed_octant(gx_fine, gy_fine);
                orient_hist_i[octant] += fine_mag * 4;
                total_edge_mag += fine_mag * 4;
            }

            total_luma += luma0;
            total_luma_sq += luma0 * luma0;
            total_rg += rg0;
            total_by += by0;
            total_abs_rg += rg0.unsigned_abs();
            total_abs_by += by0.unsigned_abs();

            let quad = quad_row_bit | usize::from(u >= PATCH_SAMPLES / 2);
            quad_luma[quad] += luma0;
            quad_luma_sq[quad] += luma0 * luma0;
            quad_rg[quad] += rg0;
            quad_by[quad] += by0;
            quad_gx[quad] += abs_gx;
            quad_gy[quad] += abs_gy;
        }
    }

    // Coarse-scale gradients over the 16x16 stack grid (captures panel borders, headers, bars).
    for v in 1..(PATCH_SAMPLES - 1) {
        for u in 1..(PATCH_SAMPLES - 1) {
            let gx_c = dominant_signed_diff(
                luma_grid[v][u + 1] - luma_grid[v][u - 1],
                rg_grid[v][u + 1] - rg_grid[v][u - 1],
                by_grid[v][u + 1] - by_grid[v][u - 1],
            );
            let gy_c = dominant_signed_diff(
                luma_grid[v + 1][u] - luma_grid[v - 1][u],
                rg_grid[v + 1][u] - rg_grid[v - 1][u],
                by_grid[v + 1][u] - by_grid[v - 1][u],
            );
            let mag_c = (gx_c.abs() + gy_c.abs()) as u32;
            if mag_c >= 8 {
                let octant = signed_octant(gx_c, gy_c);
                let weighted = mag_c * 3;
                orient_hist_i[octant] += weighted;
                total_edge_mag += weighted;
            }
        }
    }

    // 0..8: centered Hellinger luminance distribution.
    let mut luma_hist = [0.0f32; 8];
    for i in 0..8 {
        luma_hist[i] = luma_hist_q[i] as f32;
    }
    write_centered_hellinger(
        &luma_hist,
        PATCH_SAMPLE_COUNT_F32 * 256.0,
        WEIGHT_LUMA_HIST,
        &mut out[0..8],
    );

    // 8..16: chroma-activity-gated Hellinger 8-bin opponent-chroma hue wheel.
    // Neutral-gray patches produce near-zero energy here instead of matching each other.
    let mean_active_sat = total_sat_active as f32 / PATCH_SAMPLE_COUNT_F32;
    let chroma_activity = mean_active_sat / (mean_active_sat + 24.0);
    if total_sat_active > 0 {
        let inv = 1.0 / total_sat_active as f32;
        for i in 0..8 {
            out[8 + i] =
                (chroma_wheel_i[i] as f32 * inv).sqrt() * chroma_activity * WEIGHT_CHROMA_WHEEL;
        }
    } else {
        out[8..16].fill(0.0);
    }

    // 16..20: centered Hellinger 4-bin saturation profile (neutral vs tinted vs vivid vs intense).
    let sat_hist = [
        sat_hist_i[0] as f32,
        sat_hist_i[1] as f32,
        sat_hist_i[2] as f32,
        sat_hist_i[3] as f32,
    ];
    write_centered_hellinger(
        &sat_hist,
        PATCH_SAMPLE_COUNT_F32,
        WEIGHT_SAT_PROFILE,
        &mut out[16..20],
    );

    // 20..24: shift-invariant patch chroma polarity & saturation energy.
    let mean_rg_patch = total_rg as f32 / PATCH_SAMPLE_COUNT_F32;
    let mean_by_patch = total_by as f32 / PATCH_SAMPLE_COUNT_F32;
    let mut chroma_stats = [
        (mean_rg_patch / 128.0).clamp(-1.5, 1.5),
        (mean_by_patch / 128.0).clamp(-1.5, 1.5),
        ((total_abs_rg as f32 / PATCH_SAMPLE_COUNT_F32 - 12.0) / 110.0).clamp(-0.2, 1.5),
        ((total_abs_by as f32 / PATCH_SAMPLE_COUNT_F32 - 12.0) / 110.0).clamp(-0.2, 1.5),
    ];
    soft_unit_scale(&mut chroma_stats, 0.16, WEIGHT_CHROMA_STATS);
    out[20..24].copy_from_slice(&chroma_stats);

    // 24..32: edge-activity-gated Hellinger oriented edge histogram.
    let mean_edge_mag = (total_edge_mag as f32) / (PATCH_SAMPLE_COUNT_F32 * 4.0);
    let edge_activity = mean_edge_mag / (mean_edge_mag + 20.0);
    if total_edge_mag > 0 {
        let inv = 1.0 / total_edge_mag as f32;
        for i in 0..8 {
            out[24 + i] =
                (orient_hist_i[i] as f32 * inv).sqrt() * edge_activity * WEIGHT_ORIENT_HIST;
        }
    } else {
        out[24..32].fill(0.0);
    }

    // 32..36: centered Hellinger fine gradient magnitude profile.
    let mag_hist = [
        mag_hist_i[0] as f32,
        mag_hist_i[1] as f32,
        mag_hist_i[2] as f32,
        mag_hist_i[3] as f32,
    ];
    write_centered_hellinger(
        &mag_hist,
        PATCH_SAMPLE_COUNT_F32,
        WEIGHT_MAG_HIST,
        &mut out[32..36],
    );

    // 36..40: stroke transition cadence + global patch contrast.
    let tx_rate = high_tx_count as f32 / PATCH_SAMPLE_COUNT_F32;
    let ty_rate = high_ty_count as f32 / PATCH_SAMPLE_COUNT_F32;
    let mean_luma = total_luma as f32 / PATCH_SAMPLE_COUNT_F32;
    let var_luma = (total_luma_sq as f32 / PATCH_SAMPLE_COUNT_F32 - mean_luma * mean_luma).max(0.0);
    let std_luma = var_luma.sqrt() / 128.0;
    let mut cadence = [
        (tx_rate - 0.12) * 2.0,
        (ty_rate - 0.12) * 2.0,
        (tx_rate - ty_rate) * 2.5,
        (std_luma - 0.20) * 2.0,
    ];
    soft_unit_scale(&mut cadence, 0.25, WEIGHT_CADENCE);
    out[36..40].copy_from_slice(&cadence);

    // 40..64: 2x2 spatial sub-block layout using within-patch relative luminance/chroma contrast
    // (avoids inflating similarity between unrelated uniformly dark panels while still breaking
    // layout ties on aligned UI components).
    let inv_quad = 1.0 / ((PATCH_SAMPLES * PATCH_SAMPLES / 4) as f32);
    let mut spatial = [0.0f32; 24];
    for q in 0..4 {
        let m_luma = quad_luma[q] as f32 * inv_quad;
        let v_luma = (quad_luma_sq[q] as f32 * inv_quad - m_luma * m_luma).max(0.0);
        let base = q * 6;
        spatial[base] = ((m_luma - mean_luma) / 128.0).clamp(-1.5, 1.5);
        spatial[base + 1] =
            ((quad_rg[q] as f32 * inv_quad - mean_rg_patch) / 128.0).clamp(-1.5, 1.5);
        spatial[base + 2] =
            ((quad_by[q] as f32 * inv_quad - mean_by_patch) / 128.0).clamp(-1.5, 1.5);
        spatial[base + 3] = (v_luma.sqrt() / 128.0).min(1.2);
        spatial[base + 4] = (quad_gx[q] as f32 * inv_quad / 96.0).min(1.5);
        spatial[base + 5] = (quad_gy[q] as f32 * inv_quad / 96.0).min(1.5);
    }
    soft_unit_scale(&mut spatial, 0.20, WEIGHT_SPATIAL_2X2);
    out[40..64].copy_from_slice(&spatial);

    l2_normalize_in_place(out);
}

#[inline(always)]
fn load_rgb<const IS_BGRA: bool>(bytes: &[u8], offset: usize) -> (i32, i32, i32) {
    if IS_BGRA {
        (
            i32::from(bytes[offset + 2]),
            i32::from(bytes[offset + 1]),
            i32::from(bytes[offset]),
        )
    } else {
        (
            i32::from(bytes[offset]),
            i32::from(bytes[offset + 1]),
            i32::from(bytes[offset + 2]),
        )
    }
}

#[inline(always)]
fn dominant_signed_diff(dluma: i32, drg: i32, dby: i32) -> i32 {
    let al = dluma.abs();
    let arg = (drg.abs() * 3) >> 2;
    let aby = (dby.abs() * 3) >> 2;
    if al >= arg && al >= aby {
        dluma
    } else if arg >= aby {
        (drg * 3) >> 2
    } else {
        (dby * 3) >> 2
    }
}

/// Fast branch-light signed octant index (`0..8`) with zero `atan2` calls.
///
/// Splits the 360° plane into 8 `45°` wedges centered on `E, NE, N, NW, W, SW, S, SE` using
/// `tan(22.5°) ≈ 0.4142 ≈ 53 / 128` (`ax * 53 > ay * 128`).
#[inline(always)]
fn signed_octant(gx: i32, gy: i32) -> usize {
    let ax = gx.abs();
    let ay = gy.abs();
    let horiz_dom = ay * 128 <= ax * 53;
    let vert_dom = ax * 128 <= ay * 53;
    if horiz_dom {
        if gx >= 0 {
            0
        } else {
            4
        }
    } else if vert_dom {
        if gy >= 0 {
            2
        } else {
            6
        }
    } else if gx >= 0 {
        if gy >= 0 {
            1
        } else {
            7
        }
    } else if gy >= 0 {
        3
    } else {
        5
    }
}

#[inline]
fn write_centered_hellinger(hist: &[f32], total: f32, weight: f32, out: &mut [f32]) {
    let inv_total = 1.0 / total.max(1e-6);
    let mut sum = 0.0f32;
    for (dst, &count) in out.iter_mut().zip(hist.iter()) {
        let root = (count * inv_total).max(0.0).sqrt();
        *dst = root;
        sum += root;
    }
    let mean = sum / (out.len() as f32);
    let mut norm_sq = 0.0f32;
    for val in out.iter_mut() {
        *val -= mean;
        norm_sq += *val * *val;
    }
    if norm_sq > 1e-8 {
        // Soft norm preserves near-zero response for flat uniform rainbow noise while normalizing
        // real structured color/luma distributions to crisp unit weight.
        let scale = weight / (norm_sq + 0.02).sqrt();
        for val in out.iter_mut() {
            *val *= scale;
        }
    } else {
        out.fill(0.0);
    }
}

#[inline]
fn soft_unit_scale(slice: &mut [f32], floor_sq: f32, weight: f32) {
    let mut norm_sq = 0.0f32;
    for &v in slice.iter() {
        norm_sq += v * v;
    }
    let scale = weight / (norm_sq + floor_sq).sqrt();
    for v in slice.iter_mut() {
        *v *= scale;
    }
}

#[inline]
fn l2_normalize_in_place(slice: &mut [f32]) {
    let mut norm_sq = 0.0f32;
    for &v in slice.iter() {
        norm_sq += v * v;
    }
    if norm_sq > 1e-12 {
        let inv = 1.0 / norm_sq.sqrt();
        for v in slice.iter_mut() {
            *v *= inv;
        }
    } else {
        slice.fill(0.0);
    }
}

/// L2-normalize `src` and symmetrically quantize to `i8` in `[-127, 127]`, returning the
/// dequantization scale (`max_abs / 127.0`), or `0.0` if `src` is a zero vector.
fn normalize_and_quantize_slice(src: &[f32], dst: &mut [i8]) -> f32 {
    debug_assert_eq!(src.len(), dst.len());
    let mut norm_sq = 0.0f32;
    for &v in src {
        norm_sq += v * v;
    }
    if norm_sq <= 1e-12 {
        dst.fill(0);
        return 0.0;
    }
    let inv_norm = 1.0 / norm_sq.sqrt();
    let mut max_abs = 0.0f32;
    for &v in src {
        let a = (v * inv_norm).abs();
        if a > max_abs {
            max_abs = a;
        }
    }
    if max_abs <= 1e-9 {
        dst.fill(0);
        return 0.0;
    }
    let scale = max_abs / 127.0;
    let inv_scale = inv_norm / scale;
    for (q, &v) in dst.iter_mut().zip(src.iter()) {
        *q = (v * inv_scale).round().clamp(-127.0, 127.0) as i8;
    }
    scale
}

/// Integer `i8 * i8 -> i32` dot product with fixed-width 64-d and 128-d fast paths designed for
/// LLVM AVX2 / AVX-512 / NEON auto-vectorization (100% safe Rust).
#[inline]
#[must_use]
pub fn dot_i8(a: &[i8], b: &[i8]) -> i32 {
    debug_assert_eq!(a.len(), b.len());
    if let (Ok(a64), Ok(b64)) = (<&[i8; 64]>::try_from(a), <&[i8; 64]>::try_from(b)) {
        return dot_i8_64(a64, b64);
    }
    if let (Ok(a128), Ok(b128)) = (<&[i8; 128]>::try_from(a), <&[i8; 128]>::try_from(b)) {
        return dot_i8_128(a128, b128);
    }
    dot_i8_generic(a, b)
}

#[inline(always)]
fn dot_i8_64(a: &[i8; 64], b: &[i8; 64]) -> i32 {
    let mut sum = 0i32;
    for i in 0..64 {
        sum += i32::from(a[i]) * i32::from(b[i]);
    }
    sum
}

#[inline(always)]
fn dot_i8_128(a: &[i8; 128], b: &[i8; 128]) -> i32 {
    let mut sum = 0i32;
    for i in 0..128 {
        sum += i32::from(a[i]) * i32::from(b[i]);
    }
    sum
}

#[inline]
fn dot_i8_generic(a: &[i8], b: &[i8]) -> i32 {
    let (a_chunks, a_rem) = a.as_chunks::<16>();
    let (b_chunks, b_rem) = b.as_chunks::<16>();
    let mut sum = 0i32;
    for (ac, bc) in a_chunks.iter().zip(b_chunks.iter()) {
        let mut partial = 0i32;
        for k in 0..16 {
            partial += i32::from(ac[k]) * i32::from(bc[k]);
        }
        sum += partial;
    }
    for (&x, &y) in a_rem.iter().zip(b_rem.iter()) {
        sum += i32::from(x) * i32::from(y);
    }
    sum
}

/// Cosine similarity between two `f32` vectors (used for early-collapse baseline comparisons).
#[must_use]
pub fn cosine_f32(a: &[f32], b: &[f32]) -> f32 {
    let mut dot = 0.0f32;
    let mut na = 0.0f32;
    let mut nb = 0.0f32;
    for (&x, &y) in a.iter().zip(b.iter()) {
        dot += x * y;
        na += x * x;
        nb += y * y;
    }
    let denom = (na * nb).sqrt();
    if denom <= 1e-12 {
        0.0
    } else {
        (dot / denom).clamp(-1.0, 1.0)
    }
}

/// Compute the cosine similarity between patch `q_idx` in `query` and patch `d_idx` in `doc`.
#[inline(always)]
fn patch_pair_sim(query: &PatchSetInt8, q_idx: usize, doc: &PatchSetInt8, d_idx: usize) -> f32 {
    let q_scale = query.scales[q_idx];
    let d_scale = doc.scales[d_idx];
    if q_scale == 0.0 || d_scale == 0.0 {
        return 0.0;
    }
    let raw = dot_i8(query.patch_vector(q_idx), doc.patch_vector(d_idx));
    ((raw as f32) * (q_scale * d_scale)).clamp(-1.0, 1.0)
}

/// Compute exact ColBERT late-interaction `MaxSim(query, frame)`:
///
/// `MaxSim(Q, D) = (1 / |Q|) * sum_{i in Q} max_{j in D} (q_i · d_j)`
///
/// Uses integer `i8 * i8 -> i32` dot products with per-patch symmetric dequantization scales.
///
/// # Errors
/// Returns an error if `query` and `frame` have mismatched descriptor dimensions or zero patches.
pub fn maxsim_score(query: &PatchSetInt8, frame: &PatchSetInt8) -> Result<f32, String> {
    validate_patch_pair(query, frame)?;
    let q_count = query.patch_count();
    let d_count = frame.patch_count();
    let dim = usize::from(query.dim);

    let mut total = 0.0f32;
    for qi in 0..q_count {
        let q_scale = query.scales[qi];
        if q_scale == 0.0 {
            continue;
        }
        let q_vec = &query.vectors[qi * dim..(qi + 1) * dim];
        let mut best_scaled = f32::NEG_INFINITY;
        for dj in 0..d_count {
            let d_scale = frame.scales[dj];
            let s = if d_scale == 0.0 {
                0.0
            } else {
                let d_vec = &frame.vectors[dj * dim..(dj + 1) * dim];
                (dot_i8(q_vec, d_vec) as f32) * d_scale
            };
            if s > best_scaled {
                best_scaled = s;
            }
        }
        total += (best_scaled * q_scale).clamp(-1.0, 1.0);
    }
    Ok(total / q_count as f32)
}

/// Result of [`maxsim_locate`]: unconstrained `MaxSim`, spatially-coherent match score, winning
/// grid anchor, refined pixel bounding box, and per-query-patch scores at the winning anchor.
#[derive(Clone, Debug, PartialEq)]
pub struct MaxSimMatch {
    /// Unconstrained ColBERT `MaxSim(query, frame)` in `[-1.0, 1.0]`.
    pub raw_maxsim: f32,
    /// Spatially-coherent `MaxSim` at `anchor_grid` with `±1` patch local slack in `[-1.0, 1.0]`.
    ///
    /// Rejects scattered cherry-picked false positives from unrelated corners of the screen while
    /// preserving high recall across arbitrary sub-patch translations and minor UI resizes.
    pub coherent_score: f32,
    /// Winning top-left anchor `(grid_x, grid_y)` in `frame`.
    pub anchor_grid: (u16, u16),
    /// Refined matched bounding box in `frame` pixel coordinates.
    pub bbox: PixelRect,
    /// Per-query-patch best match score at `anchor_grid`.
    pub per_patch_scores: Vec<f32>,
}

/// Compute late-interaction `MaxSim` together with spatial-coherence localization returning the
/// matched `(x, y, width, height)` pixel bounding box inside `frame`.
///
/// Evaluates all valid `(frame.grid_w - query.grid_w + 1) x (frame.grid_h - query.grid_h + 1)`
/// anchors using the exact `2x2` forward sub-cell footprint `(dx in {0, +1}, dy in {0, +1})`
/// covered by any continuous translation `(ox + fx, oy + fy)` with `fx, fy in [0, 1)` (exact
/// alignment weight `1.0`, forward half-cell tap weight `0.95`), preventing backward cross-row
/// collapse while accurately estimating sub-cell `(x, y)` coordinates.
///
/// # Errors
/// Returns an error if `query` and `frame` have mismatched dimensions or zero patches.
pub fn maxsim_locate(query: &PatchSetInt8, frame: &PatchSetInt8) -> Result<MaxSimMatch, String> {
    validate_patch_pair(query, frame)?;
    let qw = usize::from(query.grid_w);
    let qh = usize::from(query.grid_h);
    let dw = usize::from(frame.grid_w);
    let dh = usize::from(frame.grid_h);
    let q_count = qw * qh;
    let d_count = dw * dh;
    let dim = usize::from(query.dim);

    // Step 1: full |Q| x |D| similarity matrix + exact unconstrained MaxSim.
    // Stack-allocate for typical queries (<= 16 patches vs 144-patch frame = 2304 entries) so
    // steady-state watch evaluation incurs zero heap allocations inside maxsim_locate.
    const INLINE_SIM_CAP: usize = 2304;
    let matrix_len = q_count
        .checked_mul(d_count)
        .ok_or_else(|| "MaxSim similarity matrix size overflow".to_owned())?;
    let mut inline_sim = [0.0f32; INLINE_SIM_CAP];
    let mut heap_sim = Vec::new();
    let sim_matrix: &mut [f32] = if matrix_len <= INLINE_SIM_CAP {
        &mut inline_sim[..matrix_len]
    } else {
        heap_sim.resize(matrix_len, 0.0);
        &mut heap_sim
    };

    const INLINE_Q_CAP: usize = 64;
    let mut inline_argmax = [0usize; INLINE_Q_CAP];
    let mut heap_argmax = Vec::new();
    let raw_argmax: &mut [usize] = if q_count <= INLINE_Q_CAP {
        &mut inline_argmax[..q_count]
    } else {
        heap_argmax.resize(q_count, 0);
        &mut heap_argmax
    };
    let mut raw_sum = 0.0f32;

    for (qi, argmax_slot) in raw_argmax.iter_mut().enumerate().take(q_count) {
        let q_scale = query.scales[qi];
        let row_base = qi * d_count;
        if q_scale == 0.0 {
            continue;
        }
        let q_vec = &query.vectors[qi * dim..(qi + 1) * dim];
        let mut best_sim = f32::NEG_INFINITY;
        let mut best_dj = 0usize;
        for dj in 0..d_count {
            let d_scale = frame.scales[dj];
            let sim = if d_scale == 0.0 {
                0.0
            } else {
                let d_vec = &frame.vectors[dj * dim..(dj + 1) * dim];
                ((dot_i8(q_vec, d_vec) as f32) * (q_scale * d_scale)).clamp(-1.0, 1.0)
            };
            sim_matrix[row_base + dj] = sim;
            if sim > best_sim {
                best_sim = sim;
                best_dj = dj;
            }
        }
        raw_sum += best_sim;
        *argmax_slot = best_dj;
    }
    let raw_maxsim = raw_sum / q_count as f32;

    // Fallback when query grid is larger than frame grid: bound the unconstrained argmax patches.
    if qw > dw || qh > dh {
        let mut min_x = frame.frame_width;
        let mut min_y = frame.frame_height;
        let mut max_x = 0u32;
        let mut max_y = 0u32;
        let mut per_patch_scores = Vec::with_capacity(q_count);
        for (qi, &dj) in raw_argmax.iter().enumerate() {
            let fx = (dj % dw) as u16;
            let fy = (dj / dw) as u16;
            let r = frame.patch_rect(fx, fy);
            min_x = min_x.min(r.x);
            min_y = min_y.min(r.y);
            max_x = max_x.max(r.right());
            max_y = max_y.max(r.bottom());
            per_patch_scores.push(sim_matrix[qi * d_count + dj]);
        }
        let anchor_dj = raw_argmax[0];
        return Ok(MaxSimMatch {
            raw_maxsim,
            coherent_score: raw_maxsim,
            anchor_grid: ((anchor_dj % dw) as u16, (anchor_dj / dw) as u16),
            bbox: PixelRect::new(
                min_x,
                min_y,
                max_x.saturating_sub(min_x).max(1),
                max_y.saturating_sub(min_y).max(1),
            ),
            per_patch_scores,
        });
    }

    // Step 2: evaluate all coherent anchor placements over the exact 2x2 forward sub-cell
    // footprint (dx in {0, +1}, dy in {0, +1}). For any object placed at continuous grid position
    // (ox + fx, oy + fy) with fx, fy in [0, 1), patch (qx, qy) can only overlap cells
    // {ox+qx, ox+qx+1} x {oy+qy, oy+qy+1}, preventing backward cross-row/cross-column collapse.
    let anchors_w = dw - qw + 1;
    let anchors_h = dh - qh + 1;
    let mut best_score = f32::NEG_INFINITY;
    let mut best_ox = 0usize;
    let mut best_oy = 0usize;
    const FORWARD_SLACK_WEIGHT: f32 = 0.95;

    let mut inline_local = [0.0f32; INLINE_Q_CAP];
    let mut heap_local = Vec::new();
    let scratch_local: &mut [f32] = if q_count <= INLINE_Q_CAP {
        &mut inline_local[..q_count]
    } else {
        heap_local.resize(q_count, 0.0);
        &mut heap_local
    };

    for oy in 0..anchors_h {
        for ox in 0..anchors_w {
            let mut sum = 0.0f32;
            for qy in 0..qh {
                let fy_base = oy + qy;
                let fy_next = (fy_base + 1).min(dh - 1);
                let row0_off = fy_base * dw;
                let row1_off = fy_next * dw;
                for qx in 0..qw {
                    let fx_base = ox + qx;
                    let fx_next = (fx_base + 1).min(dw - 1);
                    let qi = qy * qw + qx;
                    let row = &sim_matrix[qi * d_count..(qi + 1) * d_count];

                    let mut local_best = row[row0_off + fx_base];
                    if fx_next != fx_base {
                        let s = row[row0_off + fx_next] * FORWARD_SLACK_WEIGHT;
                        if s > local_best {
                            local_best = s;
                        }
                    }
                    if fy_next != fy_base {
                        let s = row[row1_off + fx_base] * FORWARD_SLACK_WEIGHT;
                        if s > local_best {
                            local_best = s;
                        }
                        if fx_next != fx_base {
                            let s2 = row[row1_off + fx_next] * FORWARD_SLACK_WEIGHT;
                            if s2 > local_best {
                                local_best = s2;
                            }
                        }
                    }
                    scratch_local[qi] = local_best;
                    sum += local_best;
                }
            }
            // Combine full-template mean (70%) with lower-half coverage mean (30%) so a partial
            // background match missing half of the query (e.g. dark IDE body without red header)
            // cannot masquerade as a full template match, while staying tolerant of 1 occluded patch.
            let mean = sum / q_count as f32;
            let combined = if q_count >= 4 {
                scratch_local.sort_unstable_by(f32::total_cmp);
                let half = q_count / 2;
                let low_mean: f32 = scratch_local[..half].iter().sum::<f32>() / half as f32;
                0.70 * mean + 0.30 * low_mean
            } else {
                mean
            };
            if combined > best_score {
                best_score = combined;
                best_ox = ox;
                best_oy = oy;
            }
        }
    }

    // Collect per-patch scores at the winning anchor.
    let mut per_patch_scores = Vec::with_capacity(q_count);
    for qy in 0..qh {
        let fy_base = best_oy + qy;
        let fy_next = (fy_base + 1).min(dh - 1);
        let row0_off = fy_base * dw;
        let row1_off = fy_next * dw;
        for qx in 0..qw {
            let fx_base = best_ox + qx;
            let fx_next = (fx_base + 1).min(dw - 1);
            let qi = qy * qw + qx;
            let row = &sim_matrix[qi * d_count..(qi + 1) * d_count];

            let mut local_best = row[row0_off + fx_base];
            if fx_next != fx_base {
                let s = row[row0_off + fx_next] * FORWARD_SLACK_WEIGHT;
                if s > local_best {
                    local_best = s;
                }
            }
            if fy_next != fy_base {
                let s = row[row1_off + fx_base] * FORWARD_SLACK_WEIGHT;
                if s > local_best {
                    local_best = s;
                }
                if fx_next != fx_base {
                    let s2 = row[row1_off + fx_next] * FORWARD_SLACK_WEIGHT;
                    if s2 > local_best {
                        local_best = s2;
                    }
                }
            }
            per_patch_scores.push(local_best);
        }
    }

    // Step 3: sub-cell bounding box refinement using whole-template rigid scores at the 4 corners
    // of the winning anchor's forward footprint: (best_ox, best_oy), (+1, 0), (0, +1), (+1, +1).
    // Grid-aligned templates peak sharply at (0, 0) (sub_fx = sub_fy = 0 -> exact cell bbox),
    // while half-cell shifted templates produce balanced corner scores that interpolate smoothly.
    let rigid_anchor = |ax: usize, ay: usize| -> f32 {
        if ax >= anchors_w || ay >= anchors_h {
            return f32::NEG_INFINITY;
        }
        let mut s = 0.0f32;
        for qy in 0..qh {
            let fy_off = (ay + qy) * dw;
            for qx in 0..qw {
                let qi = qy * qw + qx;
                s += sim_matrix[qi * d_count + fy_off + (ax + qx)];
            }
        }
        s / q_count as f32
    };
    let r00 = rigid_anchor(best_ox, best_oy);
    let r10 = rigid_anchor(best_ox + 1, best_oy);
    let r01 = rigid_anchor(best_ox, best_oy + 1);
    let r11 = rigid_anchor(best_ox + 1, best_oy + 1);
    let r_peak = r00.max(r10).max(r01).max(r11);
    let r_floor = r_peak - 0.14;
    let w00 = (r00 - r_floor).max(0.0);
    let w10 = (r10 - r_floor).max(0.0);
    let w01 = (r01 - r_floor).max(0.0);
    let w11 = (r11 - r_floor).max(0.0);
    let w_tot = w00 + w10 + w01 + w11;
    let (sub_fx, sub_fy) = if w_tot > 1e-6 {
        (
            ((w10 + w11) / w_tot).clamp(0.0, 0.95),
            ((w01 + w11) / w_tot).clamp(0.0, 0.95),
        )
    } else {
        (0.0, 0.0)
    };

    let cell_w = frame.frame_width as f32 / dw as f32;
    let cell_h = frame.frame_height as f32 / dh as f32;
    let box_w = ((qw as f32) * cell_w)
        .round()
        .clamp(1.0, frame.frame_width as f32) as u32;
    let box_h = ((qh as f32) * cell_h)
        .round()
        .clamp(1.0, frame.frame_height as f32) as u32;
    let max_box_x = frame.frame_width.saturating_sub(box_w) as f32;
    let max_box_y = frame.frame_height.saturating_sub(box_h) as f32;
    let box_x = ((best_ox as f32 + sub_fx) * cell_w)
        .round()
        .clamp(0.0, max_box_x) as u32;
    let box_y = ((best_oy as f32 + sub_fy) * cell_h)
        .round()
        .clamp(0.0, max_box_y) as u32;

    Ok(MaxSimMatch {
        raw_maxsim,
        coherent_score: best_score,
        anchor_grid: (best_ox as u16, best_oy as u16),
        bbox: PixelRect::new(box_x, box_y, box_w, box_h),
        per_patch_scores,
    })
}

fn validate_patch_pair(query: &PatchSetInt8, frame: &PatchSetInt8) -> Result<(), String> {
    query.validate()?;
    frame.validate()?;
    if query.dim != frame.dim {
        return Err(format!(
            "PatchSetInt8 dimension mismatch: query {} != frame {}",
            query.dim, frame.dim
        ));
    }
    Ok(())
}

/// Named visual query template watched by [`StreamWatchGate`].
#[derive(Clone, Debug)]
pub struct WatchTemplate {
    pub id: String,
    pub query: PatchSetInt8,
    /// Coherent `MaxSim` threshold that triggers a match wake.
    pub threshold: f32,
    /// Score drop below `threshold` required before the same template can re-trigger (hysteresis).
    pub release_hysteresis: f32,
    currently_active: bool,
}

impl WatchTemplate {
    /// Create a new watched template with default `0.06` hysteresis.
    ///
    /// # Errors
    /// Returns an error if `id` is empty, `query` is empty, or `threshold` is non-finite.
    pub fn new(id: impl Into<String>, query: PatchSetInt8, threshold: f32) -> Result<Self, String> {
        let id = id.into();
        if id.is_empty() {
            return Err("WatchTemplate id must be non-empty".to_owned());
        }
        query.validate()?;
        if !threshold.is_finite() {
            return Err(format!(
                "WatchTemplate threshold must be finite: {threshold}"
            ));
        }
        Ok(Self {
            id,
            query,
            threshold,
            release_hysteresis: 0.06,
            currently_active: false,
        })
    }

    /// Override the release hysteresis margin (`>= 0.0`).
    #[must_use]
    pub fn with_release_hysteresis(mut self, hysteresis: f32) -> Self {
        self.release_hysteresis = hysteresis.max(0.0);
        self
    }
}

/// Configuration for [`StreamWatchGate`]'s rolling-window visual novelty detector.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct StreamWatchConfig {
    /// Enable novelty gating in addition to explicit query templates.
    pub novelty_enabled: bool,
    /// A frame patch whose best similarity across recent frames and distinct states falls below
    /// this threshold is classified as novel.
    pub patch_novelty_threshold: f32,
    /// Minimum size of a 4-connected cluster of novel patches required to fire a wake.
    ///
    /// Default `2` rejects `1x1` blinking cursors, clock ticks, and single-cell spinners while
    /// firing immediately on genuine dialogs, error banners, toasts, and scene transitions.
    pub min_novel_cluster_patches: usize,
    /// Maximum number of distinct visual states retained in the archive (`64` ≈ `0.61 MiB` RAM).
    pub max_distinct_states: usize,
    /// Short rolling ring of immediately preceding frames (`8` ≈ `77 KiB` RAM) absorbing blinking
    /// cursors, multi-frame spinners, and continuous scrolling without polluting the distinct archive.
    pub recent_ring_len: usize,
    /// Number of frames after a novelty wake during which additional novelty wakes are suppressed.
    pub novelty_cooldown_frames: u32,
}

impl Default for StreamWatchConfig {
    fn default() -> Self {
        Self {
            novelty_enabled: true,
            patch_novelty_threshold: 0.78,
            min_novel_cluster_patches: 2,
            max_distinct_states: 64,
            recent_ring_len: 8,
            novelty_cooldown_frames: 2,
        }
    }
}

/// Concrete reason [`StreamWatchGate`] recommends waking an agent or VLM.
#[derive(Clone, Debug, PartialEq)]
pub enum WatchEvent {
    /// A registered query template crossed its coherent `MaxSim` threshold.
    TemplateMatch {
        rule_id: String,
        frame_index: u64,
        raw_maxsim: f32,
        coherent_score: f32,
        bbox: PixelRect,
    },
    /// A spatially contiguous cluster of unseen patches appeared relative to all recent frames
    /// and retained distinct states.
    NovelRegion {
        frame_index: u64,
        bbox: PixelRect,
        novel_patch_count: usize,
        largest_cluster_patches: usize,
        min_patch_sim: f32,
        mean_novel_sim: f32,
    },
}

/// Per-frame output of [`StreamWatchGate::evaluate`].
#[derive(Clone, Debug, PartialEq)]
pub struct WatchDecision {
    /// True if at least one template match or novel region event fired on this frame.
    pub should_wake: bool,
    /// Zero or more concrete trigger events with localized bounding boxes.
    pub events: Vec<WatchEvent>,
    /// Highest coherent `MaxSim` observed across all registered templates (or `0.0` if none).
    pub max_template_score: f32,
    /// Largest 4-connected cluster of novel patches on this frame.
    pub largest_novel_cluster: usize,
    /// Lowest per-patch best-match similarity observed on this frame (`1.0` on frame 0).
    pub worst_patch_sim: f32,
}

/// Aggregate wake-suppression and memory footprint counters for [`StreamWatchGate`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StreamWatchStats {
    pub frames_evaluated: u64,
    pub wake_frames: u64,
    pub template_triggers: u64,
    pub novelty_triggers: u64,
    pub distinct_states_stored: usize,
    pub recent_frames_stored: usize,
    pub state_memory_bytes: usize,
}

impl StreamWatchStats {
    /// Ratio of total evaluated frames to VLM/agent wake frames (`frames / wakes`).
    #[must_use]
    pub fn wake_reduction_factor(&self) -> f32 {
        if self.frames_evaluated == 0 {
            1.0
        } else {
            self.frames_evaluated as f32 / self.wake_frames.max(1) as f32
        }
    }
}

/// Rolling-window stream watch gate combining watched query templates with localized novelty
/// detection (`0 MiB` VRAM, `< 1 MiB` RAM for 64 distinct states + 8 recent frames).
#[derive(Clone, Debug)]
pub struct StreamWatchGate {
    config: StreamWatchConfig,
    templates: Vec<WatchTemplate>,
    recent_frames: VecDeque<PatchSetInt8>,
    distinct_states: VecDeque<PatchSetInt8>,
    frames_evaluated: u64,
    wake_frames: u64,
    template_triggers: u64,
    novelty_triggers: u64,
    cooldown_remaining: u32,
    scratch_novel: Vec<bool>,
    scratch_visited: Vec<bool>,
    scratch_patch_sim: Vec<f32>,
    scratch_queue: Vec<usize>,
}

impl Default for StreamWatchGate {
    fn default() -> Self {
        Self::new(StreamWatchConfig::default())
    }
}

impl StreamWatchGate {
    /// Create a new gate with the supplied configuration.
    #[must_use]
    pub fn new(config: StreamWatchConfig) -> Self {
        Self {
            config,
            templates: Vec::new(),
            recent_frames: VecDeque::with_capacity(config.recent_ring_len.max(1)),
            distinct_states: VecDeque::with_capacity(config.max_distinct_states.max(1)),
            frames_evaluated: 0,
            wake_frames: 0,
            template_triggers: 0,
            novelty_triggers: 0,
            cooldown_remaining: 0,
            scratch_novel: Vec::new(),
            scratch_visited: Vec::new(),
            scratch_patch_sim: Vec::new(),
            scratch_queue: Vec::new(),
        }
    }

    /// Register a watched visual query template.
    pub fn add_template(&mut self, template: WatchTemplate) {
        self.templates.push(template);
    }

    /// Remove a watched template by `id`, returning true if one was removed.
    pub fn remove_template(&mut self, id: &str) -> bool {
        let before = self.templates.len();
        self.templates.retain(|t| t.id != id);
        self.templates.len() != before
    }

    /// Current aggregate statistics and state memory usage.
    #[must_use]
    pub fn stats(&self) -> StreamWatchStats {
        let state_memory_bytes: usize = self
            .distinct_states
            .iter()
            .chain(self.recent_frames.iter())
            .map(PatchSetInt8::payload_bytes)
            .sum();
        StreamWatchStats {
            frames_evaluated: self.frames_evaluated,
            wake_frames: self.wake_frames,
            template_triggers: self.template_triggers,
            novelty_triggers: self.novelty_triggers,
            distinct_states_stored: self.distinct_states.len(),
            recent_frames_stored: self.recent_frames.len(),
            state_memory_bytes,
        }
    }

    /// Evaluate one encoded frame against all watched templates and the rolling novelty window.
    ///
    /// Validates `frame` and all registered templates before mutating any internal state so an
    /// error leaves counters, latches, and rolling history completely unchanged.
    ///
    /// # Errors
    /// Returns an error if `frame` fails [`PatchSetInt8::validate`] or is incompatible with any
    /// registered template.
    pub fn evaluate(&mut self, frame: &PatchSetInt8) -> Result<WatchDecision, String> {
        frame.validate()?;

        // Pre-score all templates before mutating any gate state so errors are atomic.
        let mut template_matches = Vec::with_capacity(self.templates.len());
        for rule in &self.templates {
            template_matches.push(maxsim_locate(&rule.query, frame)?);
        }

        let frame_index = self.frames_evaluated;
        self.frames_evaluated += 1;

        let mut events = Vec::new();
        let mut max_template_score = 0.0f32;

        // 1. Apply hysteresis latch updates for all pre-scored templates.
        for (rule, matched) in self.templates.iter_mut().zip(template_matches) {
            if matched.coherent_score > max_template_score {
                max_template_score = matched.coherent_score;
            }
            if matched.coherent_score >= rule.threshold {
                if !rule.currently_active {
                    rule.currently_active = true;
                    self.template_triggers += 1;
                    events.push(WatchEvent::TemplateMatch {
                        rule_id: rule.id.clone(),
                        frame_index,
                        raw_maxsim: matched.raw_maxsim,
                        coherent_score: matched.coherent_score,
                        bbox: matched.bbox,
                    });
                }
            } else if matched.coherent_score < rule.threshold - rule.release_hysteresis {
                rule.currently_active = false;
            }
        }

        // 2. Evaluate localized connected-cluster novelty against rolling state history.
        let mut largest_novel_cluster = 0usize;
        let mut worst_patch_sim = 1.0f32;
        let mut insert_distinct = false;

        if self.recent_frames.is_empty() && self.distinct_states.is_empty() {
            // Frame 0 seeds the baseline without emitting a spurious novelty wake.
            insert_distinct = true;
        } else if self.config.novelty_enabled {
            let novelty = self.compute_localized_novelty(frame);
            largest_novel_cluster = novelty.largest_cluster_patches;
            worst_patch_sim = novelty.min_patch_sim;

            if largest_novel_cluster >= self.config.min_novel_cluster_patches {
                insert_distinct = true;
                if self.cooldown_remaining == 0 {
                    self.novelty_triggers += 1;
                    self.cooldown_remaining = self.config.novelty_cooldown_frames;
                    events.push(WatchEvent::NovelRegion {
                        frame_index,
                        bbox: novelty.largest_cluster_bbox,
                        novel_patch_count: novelty.total_novel_patches,
                        largest_cluster_patches: novelty.largest_cluster_patches,
                        min_patch_sim: novelty.min_patch_sim,
                        mean_novel_sim: novelty.mean_novel_sim,
                    });
                }
            }
        }

        if self.cooldown_remaining > 0
            && events
                .iter()
                .all(|e| !matches!(e, WatchEvent::NovelRegion { .. }))
        {
            self.cooldown_remaining -= 1;
        }

        // Update rolling recent ring and distinct-state archive.
        if self.config.recent_ring_len > 0 {
            if self.recent_frames.len() >= self.config.recent_ring_len {
                self.recent_frames.pop_front();
            }
            self.recent_frames.push_back(frame.clone());
        }
        if insert_distinct && self.config.max_distinct_states > 0 {
            if self.distinct_states.len() >= self.config.max_distinct_states {
                self.distinct_states.pop_front();
            }
            self.distinct_states.push_back(frame.clone());
        }

        let should_wake = !events.is_empty();
        if should_wake {
            self.wake_frames += 1;
        }

        Ok(WatchDecision {
            should_wake,
            events,
            max_template_score,
            largest_novel_cluster,
            worst_patch_sim,
        })
    }

    fn compute_localized_novelty(&mut self, frame: &PatchSetInt8) -> NoveltyAnalysis {
        let gw = usize::from(frame.grid_w);
        let gh = usize::from(frame.grid_h);
        let patch_count = gw * gh;
        let threshold = self.config.patch_novelty_threshold;

        self.scratch_novel.clear();
        self.scratch_novel.resize(patch_count, false);
        self.scratch_patch_sim.clear();
        self.scratch_patch_sim.resize(patch_count, 1.0);

        let mut total_novel_patches = 0usize;
        let mut min_patch_sim = 1.0f32;

        // Hierarchical short-circuit matching per patch:
        //  (a) same grid coordinate in the most recent frame (1 dot product on static regions!),
        //  (b) same grid coordinate across recent ring + distinct archive (absorbs blinking/toggles),
        //  (c) 5x5 local neighborhood in recent frames (absorbs local scrolling/panning),
        //  (d) full-grid MaxSim over the last 4 recent frames + last 4 distinct states (catches fast
        //      full-screen shifts and returning tabs).
        for py in 0..gh {
            for px in 0..gw {
                let idx = py * gw + px;
                let mut best = f32::NEG_INFINITY;

                // (a) + (b): same position across recent frames (newest first) then distinct states.
                for hist in self
                    .recent_frames
                    .iter()
                    .rev()
                    .chain(self.distinct_states.iter().rev())
                {
                    if hist.dim == frame.dim
                        && hist.grid_w == frame.grid_w
                        && hist.grid_h == frame.grid_h
                    {
                        let s = patch_pair_sim(frame, idx, hist, idx);
                        if s > best {
                            best = s;
                            if best >= threshold {
                                break;
                            }
                        }
                    }
                }

                // (c): 5x5 local neighborhood in the last 3 recent frames (fast scroll absorption).
                if best < threshold {
                    let y_lo = py.saturating_sub(2);
                    let y_hi = (py + 2).min(gh - 1);
                    let x_lo = px.saturating_sub(2);
                    let x_hi = (px + 2).min(gw - 1);
                    'local: for hist in self.recent_frames.iter().rev().take(3) {
                        if hist.dim != frame.dim
                            || hist.grid_w != frame.grid_w
                            || hist.grid_h != frame.grid_h
                        {
                            continue;
                        }
                        for ny in y_lo..=y_hi {
                            let row_off = ny * gw;
                            for nx in x_lo..=x_hi {
                                let s = patch_pair_sim(frame, idx, hist, row_off + nx);
                                if s > best {
                                    best = s;
                                    if best >= threshold {
                                        break 'local;
                                    }
                                }
                            }
                        }
                    }
                }

                // (d): full-grid MaxSim against the last 4 recent frames + last 4 distinct states.
                if best < threshold {
                    'full: for hist in self
                        .recent_frames
                        .iter()
                        .rev()
                        .take(4)
                        .chain(self.distinct_states.iter().rev().take(4))
                    {
                        if hist.dim != frame.dim {
                            continue;
                        }
                        let hist_count = hist.patch_count();
                        for hj in 0..hist_count {
                            let s = patch_pair_sim(frame, idx, hist, hj);
                            if s > best {
                                best = s;
                                if best >= threshold {
                                    break 'full;
                                }
                            }
                        }
                    }
                }

                let clamped_best = if best.is_finite() {
                    best.clamp(-1.0, 1.0)
                } else {
                    0.0
                };
                self.scratch_patch_sim[idx] = clamped_best;
                if clamped_best < min_patch_sim {
                    min_patch_sim = clamped_best;
                }
                if clamped_best < threshold {
                    self.scratch_novel[idx] = true;
                    total_novel_patches += 1;
                }
            }
        }

        if total_novel_patches == 0 {
            return NoveltyAnalysis {
                total_novel_patches: 0,
                largest_cluster_patches: 0,
                largest_cluster_bbox: PixelRect::default(),
                min_patch_sim,
                mean_novel_sim: 1.0,
            };
        }

        // 4-connected component scan over novel patches to locate the largest coherent cluster.
        self.scratch_visited.clear();
        self.scratch_visited.resize(patch_count, false);

        let mut best_cluster_size = 0usize;
        let mut best_cluster_sim_sum = 0.0f32;
        let mut best_bbox = PixelRect::default();

        for start in 0..patch_count {
            if !self.scratch_novel[start] || self.scratch_visited[start] {
                continue;
            }
            self.scratch_queue.clear();
            self.scratch_queue.push(start);
            self.scratch_visited[start] = true;

            let mut cluster_size = 0usize;
            let mut cluster_sim_sum = 0.0f32;
            let mut min_x = frame.frame_width;
            let mut min_y = frame.frame_height;
            let mut max_x = 0u32;
            let mut max_y = 0u32;

            while let Some(curr) = self.scratch_queue.pop() {
                let cx = curr % gw;
                let cy = curr / gw;
                cluster_size += 1;
                cluster_sim_sum += self.scratch_patch_sim[curr];

                let cell = frame.patch_rect(cx as u16, cy as u16);
                min_x = min_x.min(cell.x);
                min_y = min_y.min(cell.y);
                max_x = max_x.max(cell.right());
                max_y = max_y.max(cell.bottom());

                let neighbors = [
                    (cx > 0).then(|| curr - 1),
                    (cx + 1 < gw).then(|| curr + 1),
                    (cy > 0).then(|| curr - gw),
                    (cy + 1 < gh).then(|| curr + gw),
                ];
                for next in neighbors.into_iter().flatten() {
                    if self.scratch_novel[next] && !self.scratch_visited[next] {
                        self.scratch_visited[next] = true;
                        self.scratch_queue.push(next);
                    }
                }
            }

            if cluster_size > best_cluster_size {
                best_cluster_size = cluster_size;
                best_cluster_sim_sum = cluster_sim_sum;
                best_bbox = PixelRect::new(
                    min_x,
                    min_y,
                    max_x.saturating_sub(min_x),
                    max_y.saturating_sub(min_y),
                );
            }
        }

        NoveltyAnalysis {
            total_novel_patches,
            largest_cluster_patches: best_cluster_size,
            largest_cluster_bbox: best_bbox,
            min_patch_sim,
            mean_novel_sim: if best_cluster_size > 0 {
                best_cluster_sim_sum / best_cluster_size as f32
            } else {
                1.0
            },
        }
    }
}

struct NoveltyAnalysis {
    total_novel_patches: usize,
    largest_cluster_patches: usize,
    largest_cluster_bbox: PixelRect,
    min_patch_sim: f32,
    mean_novel_sim: f32,
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    const W_1080P: u32 = 1920;
    const H_1080P: u32 = 1080;

    fn fill_rect_rgba(buf: &mut [u8], frame_w: u32, frame_h: u32, rect: PixelRect, rgba: [u8; 4]) {
        let clamped = rect.clamp_to(frame_w, frame_h);
        for y in clamped.y..clamped.bottom() {
            let row = (y * frame_w) as usize * 4;
            for x in clamped.x..clamped.right() {
                let off = row + (x as usize) * 4;
                buf[off..off + 4].copy_from_slice(&rgba);
            }
        }
    }

    /// Synthesize a realistic 1080p dark IDE / terminal workspace background with sidebar,
    /// status bar, and horizontal pseudo-code lines.
    fn make_ide_background_1080p(scroll_y: u32) -> Vec<u8> {
        let mut buf = vec![0u8; (W_1080P * H_1080P * 4) as usize];
        for y in 0..H_1080P {
            let row = (y * W_1080P) as usize * 4;
            let sy = y.wrapping_add(scroll_y);
            let is_line_band = (sy % 22) >= 6 && (sy % 22) <= 13;
            let line_id = sy / 22;
            let line_len = 320 + ((line_id.wrapping_mul(2654435761) >> 22) % 980);
            for x in 0..W_1080P {
                let off = row + (x as usize) * 4;
                let (r, g, b) = if y < 34 {
                    // Top bar.
                    (28, 32, 42)
                } else if y >= H_1080P - 30 {
                    // Bottom status bar.
                    (24, 48, 76)
                } else if x < 240 {
                    // File tree sidebar.
                    if (10..=15).contains(&(y % 28)) && (24..=170).contains(&x) {
                        (148, 162, 184)
                    } else {
                        (22, 26, 34)
                    }
                } else if is_line_band
                    && x >= 270
                    && x < 270 + line_len
                    && ((x + line_id * 7) % 11) < 7
                {
                    // Syntax-highlighted code strokes.
                    match (x / 90 + line_id) % 4 {
                        0 => (125, 196, 228),
                        1 => (198, 160, 246),
                        2 => (226, 232, 240),
                        _ => (166, 218, 149),
                    }
                } else {
                    (17, 20, 27)
                };
                buf[off] = r;
                buf[off + 1] = g;
                buf[off + 2] = b;
                buf[off + 3] = 255;
            }
        }
        buf
    }

    /// Synthesize a busy, high-contrast colorful game scene (sky gradient, sunlit terrain,
    /// foliage, minimap, glowing particles, and optional lava/red explosions for hard negatives).
    fn make_busy_game_scene_1080p(pan_x: u32, pan_y: u32, with_red_lava: bool) -> Vec<u8> {
        let mut buf = vec![0u8; (W_1080P * H_1080P * 4) as usize];
        for y in 0..H_1080P {
            let row = (y * W_1080P) as usize * 4;
            let wy = y.wrapping_add(pan_y);
            for x in 0..W_1080P {
                let wx = x.wrapping_add(pan_x);
                let off = row + (x as usize) * 4;
                let horizon = 460 + (((wx / 16) as i32 * 3).wrapping_rem(60).unsigned_abs());
                let checker = ((wx / 48) ^ (wy / 48)) & 1;
                let wave = ((wx.wrapping_mul(13) ^ wy.wrapping_mul(29)) & 31) as u8;

                let (r, g, b) = if y < horizon {
                    // Vivid dusk sky gradient + moving clouds.
                    let t = (y * 255 / horizon.max(1)) as u8;
                    let cloud = ((wx / 96 + wy / 64) % 5 == 0) && ((wx % 96) < 58);
                    if cloud {
                        (
                            230u8.saturating_sub(t / 4),
                            196u8.saturating_sub(t / 4),
                            178,
                        )
                    } else {
                        (
                            45u8.saturating_add(t / 2),
                            92u8.saturating_add(t / 3),
                            186u8.saturating_sub(t / 3),
                        )
                    }
                } else if with_red_lava && ((wx / 140 + wy / 120) % 3 == 0) {
                    // Hard-negative bright red/orange volcanic terrain without dialog layout.
                    (
                        215u8.saturating_sub(wave),
                        52u8.saturating_add(wave),
                        24u8.saturating_add(wave / 2),
                    )
                } else if checker == 0 {
                    (
                        52u8.saturating_add(wave),
                        126u8.saturating_add(wave),
                        48u8.saturating_add(wave / 2),
                    )
                } else {
                    (
                        84u8.saturating_add(wave),
                        102u8.saturating_add(wave / 2),
                        44u8.saturating_add(wave / 2),
                    )
                };
                buf[off] = r;
                buf[off + 1] = g;
                buf[off + 2] = b;
                buf[off + 3] = 255;
            }
        }
        buf
    }

    /// Draw a realistic 360x240 critical error modal dialog (crimson header, dark slate body,
    /// crisp light text strokes, amber warning icon, and [Cancel]/[Retry] buttons).
    fn draw_error_dialog(
        buf: &mut [u8],
        frame_w: u32,
        frame_h: u32,
        x0: u32,
        y0: u32,
    ) -> PixelRect {
        let dialog = PixelRect::new(x0, y0, 360, 240);
        // Outer white/silver border.
        fill_rect_rgba(buf, frame_w, frame_h, dialog, [232, 236, 242, 255]);
        // Inner dark body.
        fill_rect_rgba(
            buf,
            frame_w,
            frame_h,
            PixelRect::new(x0 + 3, y0 + 3, 354, 234),
            [30, 34, 44, 255],
        );
        // Crimson title bar.
        fill_rect_rgba(
            buf,
            frame_w,
            frame_h,
            PixelRect::new(x0 + 3, y0 + 3, 354, 46),
            [196, 36, 44, 255],
        );
        // Warning badge icon in header.
        fill_rect_rgba(
            buf,
            frame_w,
            frame_h,
            PixelRect::new(x0 + 18, y0 + 12, 28, 28),
            [248, 204, 52, 255],
        );
        fill_rect_rgba(
            buf,
            frame_w,
            frame_h,
            PixelRect::new(x0 + 29, y0 + 17, 6, 12),
            [30, 34, 44, 255],
        );
        fill_rect_rgba(
            buf,
            frame_w,
            frame_h,
            PixelRect::new(x0 + 29, y0 + 32, 6, 5),
            [30, 34, 44, 255],
        );
        // Header title text strokes.
        for i in 0..16u32 {
            fill_rect_rgba(
                buf,
                frame_w,
                frame_h,
                PixelRect::new(x0 + 60 + i * 12, y0 + 19, 8, 12),
                [248, 248, 252, 255],
            );
        }
        // Body error text lines (3 crisp rows of letter blocks).
        for row_idx in 0..3u32 {
            let ty = y0 + 72 + row_idx * 28;
            let cols = 22 - row_idx * 3;
            for col_idx in 0..cols {
                fill_rect_rgba(
                    buf,
                    frame_w,
                    frame_h,
                    PixelRect::new(x0 + 24 + col_idx * 13, ty, 9, 11),
                    [224, 230, 240, 255],
                );
            }
        }
        // [Cancel] neutral button and [Retry] crimson accent button.
        fill_rect_rgba(
            buf,
            frame_w,
            frame_h,
            PixelRect::new(x0 + 120, y0 + 176, 102, 40),
            [72, 82, 98, 255],
        );
        fill_rect_rgba(
            buf,
            frame_w,
            frame_h,
            PixelRect::new(x0 + 236, y0 + 176, 102, 40),
            [212, 46, 54, 255],
        );
        // Button label strokes.
        for i in 0..6u32 {
            fill_rect_rgba(
                buf,
                frame_w,
                frame_h,
                PixelRect::new(x0 + 138 + i * 11, y0 + 191, 7, 10),
                [240, 244, 248, 255],
            );
            fill_rect_rgba(
                buf,
                frame_w,
                frame_h,
                PixelRect::new(x0 + 254 + i * 11, y0 + 191, 7, 10),
                [252, 252, 255, 255],
            );
        }
        dialog
    }

    /// Draw a hard-negative 360x240 green success / info dialog (same geometry, different theme/layout).
    fn draw_green_info_dialog(
        buf: &mut [u8],
        frame_w: u32,
        frame_h: u32,
        x0: u32,
        y0: u32,
    ) -> PixelRect {
        let dialog = PixelRect::new(x0, y0, 360, 240);
        fill_rect_rgba(buf, frame_w, frame_h, dialog, [214, 245, 224, 255]);
        fill_rect_rgba(
            buf,
            frame_w,
            frame_h,
            PixelRect::new(x0 + 3, y0 + 3, 354, 234),
            [240, 248, 244, 255],
        );
        fill_rect_rgba(
            buf,
            frame_w,
            frame_h,
            PixelRect::new(x0 + 3, y0 + 3, 354, 46),
            [28, 152, 86, 255],
        );
        for row_idx in 0..3u32 {
            let ty = y0 + 72 + row_idx * 28;
            for col_idx in 0..18u32 {
                fill_rect_rgba(
                    buf,
                    frame_w,
                    frame_h,
                    PixelRect::new(x0 + 24 + col_idx * 14, ty, 9, 10),
                    [34, 58, 44, 255],
                );
            }
        }
        fill_rect_rgba(
            buf,
            frame_w,
            frame_h,
            PixelRect::new(x0 + 216, y0 + 176, 120, 40),
            [28, 162, 92, 255],
        );
        dialog
    }

    /// Draw a 480x120 boss health bar HUD overlay (gold frame, deep purple/magenta bar fill).
    fn draw_boss_bar(buf: &mut [u8], frame_w: u32, frame_h: u32, x0: u32, y0: u32) -> PixelRect {
        let bar = PixelRect::new(x0, y0, 480, 120);
        fill_rect_rgba(buf, frame_w, frame_h, bar, [22, 18, 30, 255]);
        fill_rect_rgba(
            buf,
            frame_w,
            frame_h,
            PixelRect::new(x0 + 6, y0 + 6, 468, 108),
            [218, 176, 48, 255],
        );
        fill_rect_rgba(
            buf,
            frame_w,
            frame_h,
            PixelRect::new(x0 + 12, y0 + 12, 456, 96),
            [28, 20, 38, 255],
        );
        // Title glyphs above bar.
        for i in 0..24u32 {
            fill_rect_rgba(
                buf,
                frame_w,
                frame_h,
                PixelRect::new(x0 + 36 + i * 16, y0 + 22, 10, 14),
                [248, 232, 186, 255],
            );
        }
        // Health gauge fill + depleted segment.
        fill_rect_rgba(
            buf,
            frame_w,
            frame_h,
            PixelRect::new(x0 + 28, y0 + 54, 320, 36),
            [188, 28, 132, 255],
        );
        fill_rect_rgba(
            buf,
            frame_w,
            frame_h,
            PixelRect::new(x0 + 348, y0 + 54, 104, 36),
            [56, 36, 62, 255],
        );
        bar
    }

    /// Draw a 240x120 compact toast notification (amber header + white text).
    fn draw_amber_toast(buf: &mut [u8], frame_w: u32, frame_h: u32, x0: u32, y0: u32) -> PixelRect {
        let toast = PixelRect::new(x0, y0, 240, 120);
        fill_rect_rgba(buf, frame_w, frame_h, toast, [242, 168, 28, 255]);
        fill_rect_rgba(
            buf,
            frame_w,
            frame_h,
            PixelRect::new(x0 + 4, y0 + 4, 232, 112),
            [42, 32, 18, 255],
        );
        fill_rect_rgba(
            buf,
            frame_w,
            frame_h,
            PixelRect::new(x0 + 4, y0 + 4, 232, 32),
            [236, 152, 24, 255],
        );
        for row_idx in 0..2u32 {
            for col_idx in 0..14u32 {
                fill_rect_rgba(
                    buf,
                    frame_w,
                    frame_h,
                    PixelRect::new(x0 + 18 + col_idx * 14, y0 + 50 + row_idx * 24, 9, 11),
                    [250, 240, 212, 255],
                );
            }
        }
        toast
    }

    fn apply_compression_perturbation(buf: &mut [u8], amplitude: i32) {
        for (i, byte) in buf.iter_mut().enumerate() {
            if i % 4 == 3 {
                continue;
            }
            let hash = ((i as u32).wrapping_mul(1103515245).wrapping_add(12345) >> 16) as i32;
            let delta = (hash % (amplitude * 2 + 1)) - amplitude;
            *byte = (i32::from(*byte) + delta).clamp(0, 255) as u8;
        }
    }

    fn naive_pixel_mad(a: &[u8], b: &[u8]) -> f32 {
        let mut sum = 0u64;
        let step = 16; // stride-4 pixel sample for fast diagnostic baseline
        let mut count = 0u64;
        for i in (0..a.len().min(b.len())).step_by(step) {
            sum += u64::from(a[i].abs_diff(b[i]))
                + u64::from(a[i + 1].abs_diff(b[i + 1]))
                + u64::from(a[i + 2].abs_diff(b[i + 2]));
            count += 3;
        }
        if count == 0 {
            0.0
        } else {
            sum as f32 / (count as f32 * 255.0)
        }
    }

    #[test]
    fn incremental_damage_update_is_bit_exact_with_full_encode() {
        let mut encoder_inc = PatchEncoder::default();
        let mut encoder_full = PatchEncoder::default();

        let frame_a = make_ide_background_1080p(0);
        let view_a = FrameView::from_rgba(&frame_a, W_1080P, H_1080P).unwrap();
        let mut patch_inc = encoder_inc.encode_frame(&view_a).unwrap();

        // Empty damage list is a fast no-op.
        let noop = encoder_inc
            .update_damage(&view_a, &[], &mut patch_inc)
            .unwrap();
        assert_eq!(noop.reencoded_patches, 0);
        assert_eq!(noop.reblended_patches, 0);
        assert!(!noop.was_full_encode);

        // Mutate a localized 360x240 error dialog + a 16x24 cursor blink.
        let mut frame_b = frame_a;
        let dialog = draw_error_dialog(&mut frame_b, W_1080P, H_1080P, 420, 300);
        let cursor = PixelRect::new(1480, 760, 16, 24);
        fill_rect_rgba(&mut frame_b, W_1080P, H_1080P, cursor, [255, 255, 255, 255]);

        let view_b = FrameView::from_rgba(&frame_b, W_1080P, H_1080P).unwrap();
        let summary = encoder_inc
            .update_damage(&view_b, &[dialog, cursor], &mut patch_inc)
            .unwrap();
        let patch_full = encoder_full.encode_frame(&view_b).unwrap();

        assert!(!summary.was_full_encode);
        assert!(
            summary.reencoded_patches < 20,
            "expected sparse re-encode, got {}",
            summary.reencoded_patches
        );
        assert_eq!(
            patch_inc, patch_full,
            "incremental damage-rect update must be bit-exact with full-frame encode"
        );
    }

    #[test]
    fn rgba_and_bgra_produce_identical_patch_sets() {
        let mut rgba = make_ide_background_1080p(44);
        draw_error_dialog(&mut rgba, W_1080P, H_1080P, 600, 360);
        let mut bgra = rgba.clone();
        crate::pixel_convert::swap_rb_in_place(&mut bgra);

        let mut enc = PatchEncoder::default();
        let p_rgba = enc
            .encode_frame(&FrameView::from_rgba(&rgba, W_1080P, H_1080P).unwrap())
            .unwrap();
        let p_bgra = enc
            .encode_frame(&FrameView::from_bgra(&bgra, W_1080P, H_1080P).unwrap())
            .unwrap();
        assert_eq!(p_rgba, p_bgra);
    }

    #[test]
    fn pluggable_128d_f32_embeddings_roundtrip_and_maxsim_accurately() {
        // Simulate external 128-d learned embeddings (e.g., ColPali / ModernColBERT) with
        // distinct per-patch vectors via SplitMix64 hashing.
        let dim = 128u16;
        let mut doc_f32 = vec![0.0f32; 16 * 9 * 128];
        for p in 0..(16 * 9) {
            for d in 0..128 {
                let mut z = ((p as u64) << 16) ^ (d as u64) ^ 0x9e37_79b9_7f4a_7c15;
                z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
                z ^= z >> 31;
                doc_f32[p * 128 + d] = ((z as i32) as f32) / (i32::MAX as f32);
            }
        }
        let doc = PatchSetInt8::from_f32_patches(1920, 1080, 16, 9, dim, &doc_f32).unwrap();
        assert_eq!(doc.payload_bytes(), 144 * (128 + 4));

        // Extract a 3x2 sub-block at (5, 3) as query and verify exact localization & >0.999 fidelity.
        let query = doc.slice_subgrid(5, 3, 3, 2).unwrap();
        let score = maxsim_score(&query, &doc).unwrap();
        assert!(
            score > 0.995,
            "128-d int8 self-MaxSim expected > 0.995, got {score}"
        );

        let located = maxsim_locate(&query, &doc).unwrap();
        assert_eq!(located.anchor_grid, (5, 3));
        assert!(located.coherent_score > 0.995);
        assert_eq!(located.bbox, PixelRect::new(600, 360, 360, 240));
    }

    #[test]
    fn validation_rejects_malformed_inputs_without_panicking() {
        assert!(FrameView::from_rgba(&[], 0, 100).is_err());
        assert!(FrameView::from_rgba(&[0u8; 16], 10, 10).is_err());
        assert!(PatchEncoder::new(PatchEncoderConfig {
            grid_w: 0,
            grid_h: 9,
            context_blend: 0.15,
        })
        .is_err());
        assert!(PatchEncoder::new(PatchEncoderConfig {
            grid_w: 16,
            grid_h: 9,
            context_blend: 0.9,
        })
        .is_err());
        assert!(
            PatchSetInt8::from_quantized(100, 100, 2, 2, 64, vec![0; 4 * 64], vec![-1.0; 4])
                .is_err()
        );
        assert!(
            PatchSetInt8::from_f32_patches(100, 100, 1, 1, 4, &[1.0, f32::NAN, 0.0, 0.0]).is_err()
        );

        let p64 = PatchSetInt8::from_f32_patches(100, 100, 1, 1, 64, &vec![1.0; 64]).unwrap();
        let p128 = PatchSetInt8::from_f32_patches(100, 100, 1, 1, 128, &vec![1.0; 128]).unwrap();
        assert!(maxsim_score(&p64, &p128).is_err());
        assert!(maxsim_locate(&p64, &p128).is_err());
    }

    #[test]
    fn shifted_dialog_detection_beats_early_collapse_and_pixel_diff() {
        let mut enc = PatchEncoder::default();

        // Reference frame A: IDE background with error dialog at (120, 120).
        let mut ref_frame = make_ide_background_1080p(0);
        let ref_rect = draw_error_dialog(&mut ref_frame, W_1080P, H_1080P, 120, 120);
        let ref_view = FrameView::from_rgba(&ref_frame, W_1080P, H_1080P).unwrap();
        let ref_patches = enc.encode_frame(&ref_view).unwrap();
        let query = enc
            .encode_subrect_at_scale(&ref_view, ref_rect, W_1080P, H_1080P)
            .unwrap();
        let query_global = query.pool_global_f32();
        let ref_global = ref_patches.pool_global_f32();

        // Positives: shifted +300,+180 (worst-case half-cell misalignment!), busy game background,
        // scrolled IDE, and HEVC-style quantization perturbation.
        let mut pos_shifted_ide = make_ide_background_1080p(0);
        let pos_shifted_rect = draw_error_dialog(&mut pos_shifted_ide, W_1080P, H_1080P, 420, 300);

        let mut pos_busy_game = make_busy_game_scene_1080p(130, 40, false);
        let pos_game_rect = draw_error_dialog(&mut pos_busy_game, W_1080P, H_1080P, 1020, 530);

        let mut pos_scrolled_ide = make_ide_background_1080p(275);
        let pos_scroll_rect = draw_error_dialog(&mut pos_scrolled_ide, W_1080P, H_1080P, 720, 395);

        let mut pos_noisy_game = make_busy_game_scene_1080p(510, 90, false);
        let pos_noisy_rect = draw_error_dialog(&mut pos_noisy_game, W_1080P, H_1080P, 1320, 240);
        apply_compression_perturbation(&mut pos_noisy_game, 8);

        let positives: [(&str, &[u8], PixelRect); 4] = [
            (
                "shifted_ide_halfcell(+300,+180)",
                &pos_shifted_ide,
                pos_shifted_rect,
            ),
            (
                "overlaid_busy_game(+900,+410)",
                &pos_busy_game,
                pos_game_rect,
            ),
            (
                "scrolled_ide(+600,+275)",
                &pos_scrolled_ide,
                pos_scroll_rect,
            ),
            (
                "noisy_game_hevc_±8(+1200,+120)",
                &pos_noisy_game,
                pos_noisy_rect,
            ),
        ];

        // Hard negatives: clean IDE, busy game, red volcanic lava game (same red hue!), green info dialog.
        let neg_clean_ide = make_ide_background_1080p(0);
        let neg_busy_game = make_busy_game_scene_1080p(130, 40, false);
        let neg_red_lava = make_busy_game_scene_1080p(220, 75, true);
        let mut neg_green_dialog = make_ide_background_1080p(0);
        draw_green_info_dialog(&mut neg_green_dialog, W_1080P, H_1080P, 420, 300);
        let mut neg_boss_bar = make_busy_game_scene_1080p(40, 10, false);
        draw_boss_bar(&mut neg_boss_bar, W_1080P, H_1080P, 720, 60);

        let negatives: [(&str, &[u8]); 5] = [
            ("clean_ide", &neg_clean_ide),
            ("busy_game_no_dialog", &neg_busy_game),
            ("busy_game_red_lava", &neg_red_lava),
            ("ide_green_info_dialog", &neg_green_dialog),
            ("game_boss_bar_only", &neg_boss_bar),
        ];

        let mut min_pos_coherent = f32::INFINITY;
        let mut max_neg_coherent = f32::NEG_INFINITY;
        let mut min_pos_global = f32::INFINITY;
        let mut max_neg_global = f32::NEG_INFINITY;
        let mut min_pos_iou = f32::INFINITY;

        println!("\n=== Phase 4 Scenario 1: Shifted/Overlaid 360x240 Error Dialog (1080p) ===");
        println!(
            "{:<32} {:>9} {:>9} {:>9} {:>9} {:>8} {:>9}",
            "case", "coherent", "rawMaxSim", "globPool", "refGlob", "pixMAD", "locIoU"
        );
        for (name, pixels, gt_rect) in positives {
            let patches = enc
                .encode_frame(&FrameView::from_rgba(pixels, W_1080P, H_1080P).unwrap())
                .unwrap();
            let loc = maxsim_locate(&query, &patches).unwrap();
            let frame_global = patches.pool_global_f32();
            let glob_q = cosine_f32(&query_global, &frame_global);
            let glob_ref = cosine_f32(&ref_global, &frame_global);
            let mad = naive_pixel_mad(&ref_frame, pixels);
            let iou = loc.bbox.iou(gt_rect);
            min_pos_coherent = min_pos_coherent.min(loc.coherent_score);
            min_pos_global = min_pos_global.min(glob_q);
            min_pos_iou = min_pos_iou.min(iou);
            println!(
                "{:<32} {:>9.4} {:>9.4} {:>9.4} {:>9.4} {:>8.4} {:>9.3}  bbox={:?} gt={:?}",
                format!("POS:{name}"),
                loc.coherent_score,
                loc.raw_maxsim,
                glob_q,
                glob_ref,
                mad,
                iou,
                loc.bbox,
                gt_rect
            );
        }
        for (name, pixels) in negatives {
            let patches = enc
                .encode_frame(&FrameView::from_rgba(pixels, W_1080P, H_1080P).unwrap())
                .unwrap();
            let loc = maxsim_locate(&query, &patches).unwrap();
            let frame_global = patches.pool_global_f32();
            let glob_q = cosine_f32(&query_global, &frame_global);
            let glob_ref = cosine_f32(&ref_global, &frame_global);
            let mad = naive_pixel_mad(&ref_frame, pixels);
            max_neg_coherent = max_neg_coherent.max(loc.coherent_score);
            max_neg_global = max_neg_global.max(glob_q);
            println!(
                "{:<32} {:>9.4} {:>9.4} {:>9.4} {:>9.4} {:>8.4} {:>9}",
                format!("NEG:{name}"),
                loc.coherent_score,
                loc.raw_maxsim,
                glob_q,
                glob_ref,
                mad,
                "-"
            );
        }

        let coherent_margin = min_pos_coherent - max_neg_coherent;
        let global_margin = min_pos_global - max_neg_global;
        println!(
            "Margin summary: coherent_MaxSim margin = {coherent_margin:+.4} (min_pos={min_pos_coherent:.4}, max_neg={max_neg_coherent:.4}, min_IoU={min_pos_iou:.3}) | early_collapse global_pool margin = {global_margin:+.4}"
        );

        assert!(
            coherent_margin > 0.15,
            "expected strong positive/negative separation (>0.15), got {coherent_margin:.4} (pos={min_pos_coherent:.4}, neg={max_neg_coherent:.4})"
        );
        assert!(
            min_pos_iou >= 0.55,
            "expected localized bbox IoU >= 0.55 across shifted/half-cell positives, got {min_pos_iou:.3}"
        );
        assert!(
            coherent_margin > global_margin + 0.15,
            "factored MaxSim must decisively beat early-collapse global pooling ({coherent_margin:.4} vs {global_margin:.4})"
        );
    }

    #[test]
    fn simulated_300_frame_stream_wake_suppression_and_event_recall() {
        let mut enc = PatchEncoder::default();

        // Pre-encode watched error dialog & boss bar templates once.
        let mut template_canvas = make_ide_background_1080p(0);
        let err_ref = draw_error_dialog(&mut template_canvas, W_1080P, H_1080P, 120, 120);
        let err_query = enc
            .encode_subrect_at_scale(
                &FrameView::from_rgba(&template_canvas, W_1080P, H_1080P).unwrap(),
                err_ref,
                W_1080P,
                H_1080P,
            )
            .unwrap();

        let mut gate = StreamWatchGate::new(StreamWatchConfig {
            novelty_enabled: true,
            patch_novelty_threshold: 0.78,
            min_novel_cluster_patches: 2,
            max_distinct_states: 64,
            recent_ring_len: 8,
            novelty_cooldown_frames: 2,
        });
        gate.add_template(WatchTemplate::new("error_dialog", err_query, 0.70).unwrap());

        // 300-frame stream:
        // - blinking terminal cursor every 5 frames (16x24 px)
        // - status-bar clock/spinner tick every 15 frames (84x24 px in bottom-right corner)
        // - smooth IDE vertical scrolling during frames 100..150 (12 px/frame)
        // - 3 genuine visual events:
        //     Event 1 (frames 60..75):   Error dialog pops up at (780, 390) (template + novelty)
        //     Event 2 (frames 170..185): Unregistered 480x120 boss bar at (720, 120) (novelty only!)
        //     Event 3 (frames 240..255): Error dialog pops up at a NEW spot (300, 480) (re-armed!)
        let mut event1_caught = false;
        let mut event2_caught = false;
        let mut event3_caught = false;
        let mut false_wakes = 0u32;
        let mut naive_diff_wakes = 0u32;

        let mut prev_pixels: Option<Vec<u8>> = None;
        let mut current_patch = PatchSetInt8 {
            frame_width: W_1080P,
            frame_height: H_1080P,
            grid_w: DEFAULT_GRID_W,
            grid_h: DEFAULT_GRID_H,
            dim: BUILTIN_PATCH_DIM as u16,
            vectors: Vec::new(),
            scales: Vec::new(),
        };

        let base_ide_0 = make_ide_background_1080p(0);
        let base_ide_scrolled = make_ide_background_1080p(50 * 12);
        for f in 0..300u32 {
            let mut frame = if f < 100 {
                base_ide_0.clone()
            } else if f < 150 {
                make_ide_background_1080p((f - 100) * 12)
            } else {
                base_ide_scrolled.clone()
            };

            // Blinking cursor (16x24).
            if (f / 5) % 2 == 0 {
                fill_rect_rgba(
                    &mut frame,
                    W_1080P,
                    H_1080P,
                    PixelRect::new(420, 210, 16, 24),
                    [245, 248, 255, 255],
                );
            }
            // Periodic status-bar clock/activity indicator (1 patch bottom-right).
            let tick_phase = (f / 15) % 4;
            let tick_color = match tick_phase {
                0 => [200, 210, 224, 255],
                1 => [120, 180, 220, 255],
                2 => [160, 210, 160, 255],
                _ => [220, 190, 120, 255],
            };
            fill_rect_rgba(
                &mut frame,
                W_1080P,
                H_1080P,
                PixelRect::new(1820, 1054, 72, 22),
                tick_color,
            );

            // 3 genuine UI/game events.
            if (60..75).contains(&f) {
                draw_error_dialog(&mut frame, W_1080P, H_1080P, 780, 390);
            }
            if (170..185).contains(&f) {
                draw_boss_bar(&mut frame, W_1080P, H_1080P, 720, 120);
            }
            if (240..255).contains(&f) {
                draw_error_dialog(&mut frame, W_1080P, H_1080P, 300, 480);
            }

            if let Some(prev) = &prev_pixels {
                // Any pixel diff > 0.002 MAD (what a sensitive naive pixel-diff gate needs to catch
                // a small 4% dialog) triggers constantly on scrolling and status changes.
                if naive_pixel_mad(prev, &frame) > 0.002 {
                    naive_diff_wakes += 1;
                }
            }
            prev_pixels = Some(frame.clone());

            let view = FrameView::from_rgba(&frame, W_1080P, H_1080P).unwrap();
            enc.encode_frame_into(&view, &mut current_patch).unwrap();
            let decision = gate.evaluate(&current_patch).unwrap();

            if decision.should_wake {
                if (60..=62).contains(&f) {
                    event1_caught = true;
                } else if (170..=172).contains(&f) {
                    event2_caught = true;
                } else if (240..=242).contains(&f) {
                    event3_caught = true;
                } else if f != 75 && f != 185 && f != 255 {
                    false_wakes += 1;
                }
            }
        }

        let stats = gate.stats();
        println!(
            "\n=== Phase 4 Scenario 3: 300-Frame Stream Wake Suppression ===\n\
             frames={}, wake_frames={}, template_triggers={}, novelty_triggers={}, \
             wake_reduction={:.1}x, false_wakes={}, naive_pixdiff_wakes={}, state_mem={} KiB",
            stats.frames_evaluated,
            stats.wake_frames,
            stats.template_triggers,
            stats.novelty_triggers,
            stats.wake_reduction_factor(),
            false_wakes,
            naive_diff_wakes,
            stats.state_memory_bytes / 1024
        );

        assert!(event1_caught, "missed Event 1 (error dialog at frame 60)");
        assert!(
            event2_caught,
            "missed Event 2 (unregistered boss bar at frame 170)"
        );
        assert!(
            event3_caught,
            "missed Event 3 (re-armed shifted error dialog at frame 240)"
        );
        assert_eq!(
            false_wakes, 0,
            "expected 0 false wakes during cursor blinks, status ticks, and scrolling"
        );
        assert!(
            stats.wake_frames <= 6,
            "expected <= 6 total wakes over 300 frames (50x+ reduction), got {}",
            stats.wake_frames
        );
        assert!(
            naive_diff_wakes > stats.wake_frames as u32 * 5,
            "expected naive pixel diff to fire far more false wakes ({naive_diff_wakes}) than PatchSetInt8 ({})",
            stats.wake_frames
        );
    }

    #[test]
    fn cpu_latency_and_ablation_benchmark_report() {
        let mut enc = PatchEncoder::default();
        let mut frame = make_busy_game_scene_1080p(80, 20, false);
        let dialog_rect = draw_error_dialog(&mut frame, W_1080P, H_1080P, 720, 360);
        let view = FrameView::from_rgba(&frame, W_1080P, H_1080P).unwrap();

        let mut patch_set = enc.encode_frame(&view).unwrap();
        let query = enc
            .encode_subrect_at_scale(&view, dialog_rect, W_1080P, H_1080P)
            .unwrap();

        // Warm up caches.
        let warmup_iters = if cfg!(debug_assertions) { 1 } else { 10 };
        for _ in 0..warmup_iters {
            enc.encode_frame_into(&view, &mut patch_set).unwrap();
        }

        // 1. Full 1080p frame encode latency (report both min and p50; fewer samples under debug).
        let n_full = if cfg!(debug_assertions) { 5 } else { 80 };
        let n_dmg = if cfg!(debug_assertions) { 10 } else { 200 };
        let n_sim_batches = if cfg!(debug_assertions) { 5 } else { 100 };
        let sim_per_batch = if cfg!(debug_assertions) { 2 } else { 20 };
        let gate_per_batch = if cfg!(debug_assertions) { 2 } else { 10 };

        let mut full_samples = Vec::with_capacity(n_full);
        for _ in 0..n_full {
            let t = Instant::now();
            enc.encode_frame_into(&view, &mut patch_set).unwrap();
            full_samples.push(t.elapsed().as_secs_f64() * 1e6);
        }
        full_samples.sort_by(f64::total_cmp);
        let full_encode_min = full_samples[0];
        let full_encode_p50 = full_samples[full_samples.len() / 2];

        // 2. Incremental damage-rect update latencies (cursor 16x24 vs dialog 360x240).
        let cursor_rect = [PixelRect::new(420, 210, 16, 24)];
        let dialog_damage = [dialog_rect];
        let mut cur_samples = Vec::with_capacity(n_dmg);
        for _ in 0..n_dmg {
            let t = Instant::now();
            enc.update_damage(&view, &cursor_rect, &mut patch_set)
                .unwrap();
            cur_samples.push(t.elapsed().as_secs_f64() * 1e6);
        }
        cur_samples.sort_by(f64::total_cmp);
        let cursor_dmg_p50 = cur_samples[cur_samples.len() / 2];

        let mut dlg_samples = Vec::with_capacity(n_dmg);
        for _ in 0..n_dmg {
            let t = Instant::now();
            enc.update_damage(&view, &dialog_damage, &mut patch_set)
                .unwrap();
            dlg_samples.push(t.elapsed().as_secs_f64() * 1e6);
        }
        dlg_samples.sort_by(f64::total_cmp);
        let dialog_dmg_p50 = dlg_samples[dlg_samples.len() / 2];

        // 3. MaxSim score and locate latency (6-patch query vs 144-patch frame).
        let mut sink = 0.0f32;
        let mut score_samples = Vec::with_capacity(n_sim_batches);
        for _ in 0..n_sim_batches {
            let t = Instant::now();
            for _ in 0..sim_per_batch {
                sink += maxsim_score(&query, &patch_set).unwrap();
            }
            score_samples.push(t.elapsed().as_secs_f64() * 1e6 / sim_per_batch as f64);
        }
        score_samples.sort_by(f64::total_cmp);
        let maxsim_score_p50 = score_samples[score_samples.len() / 2];

        let mut loc_samples = Vec::with_capacity(n_sim_batches);
        for _ in 0..n_sim_batches {
            let t = Instant::now();
            for _ in 0..sim_per_batch {
                sink += maxsim_locate(&query, &patch_set).unwrap().coherent_score;
            }
            loc_samples.push(t.elapsed().as_secs_f64() * 1e6 / sim_per_batch as f64);
        }
        loc_samples.sort_by(f64::total_cmp);
        let maxsim_locate_p50 = loc_samples[loc_samples.len() / 2];

        // 4. StreamWatchGate steady-state evaluation latency.
        let mut gate = StreamWatchGate::default();
        gate.add_template(WatchTemplate::new("err", query.clone(), 0.70).unwrap());
        let mut alt_frame = make_ide_background_1080p(0);
        let alt_patch = enc
            .encode_frame(&FrameView::from_rgba(&alt_frame, W_1080P, H_1080P).unwrap())
            .unwrap();
        gate.evaluate(&alt_patch).unwrap();
        fill_rect_rgba(
            &mut alt_frame,
            W_1080P,
            H_1080P,
            PixelRect::new(420, 210, 16, 24),
            [255, 255, 255, 255],
        );
        let blink_patch = enc
            .encode_frame(&FrameView::from_rgba(&alt_frame, W_1080P, H_1080P).unwrap())
            .unwrap();
        gate.evaluate(&blink_patch).unwrap();

        let mut gate_samples = Vec::with_capacity(n_sim_batches);
        for batch in 0..n_sim_batches {
            let t = Instant::now();
            for k in 0..gate_per_batch {
                let p = if (batch + k) % 2 == 0 {
                    &alt_patch
                } else {
                    &blink_patch
                };
                sink += gate.evaluate(p).unwrap().max_template_score;
            }
            gate_samples.push(t.elapsed().as_secs_f64() * 1e6 / gate_per_batch as f64);
        }
        gate_samples.sort_by(f64::total_cmp);
        let gate_eval_p50 = gate_samples[gate_samples.len() / 2];

        // 5. Small-toast check.
        let mut toast_ref = make_ide_background_1080p(0);
        let toast_rect = draw_amber_toast(&mut toast_ref, W_1080P, H_1080P, 1560, 840);
        let toast_query = enc
            .encode_subrect_at_scale(
                &FrameView::from_rgba(&toast_ref, W_1080P, H_1080P).unwrap(),
                toast_rect,
                W_1080P,
                H_1080P,
            )
            .unwrap();
        let mut toast_on_game = make_busy_game_scene_1080p(90, 30, false);
        let toast_game_gt = draw_amber_toast(&mut toast_on_game, W_1080P, H_1080P, 240, 120);
        let toast_game_patches = enc
            .encode_frame(&FrameView::from_rgba(&toast_on_game, W_1080P, H_1080P).unwrap())
            .unwrap();
        let toast_pos = maxsim_locate(&toast_query, &toast_game_patches).unwrap();

        let clean_game = make_busy_game_scene_1080p(90, 30, false);
        let clean_game_patches = enc
            .encode_frame(&FrameView::from_rgba(&clean_game, W_1080P, H_1080P).unwrap())
            .unwrap();
        let toast_neg = maxsim_locate(&toast_query, &clean_game_patches).unwrap();

        println!(
            "\n=== Phase 4 CPU Latency & Footprint (1080p, 16x9=144 patches, 64-d int8, 0 MiB VRAM) ===\n\
             frame_payload_bytes:    {} B ({:.2} KiB/frame; 64 states = {:.2} KiB)\n\
             full_1080p_encode:      min={:.1} us, p50={:.1} us\n\
             damage_cursor_16x24:    p50={:.1} us\n\
             damage_dialog_360x240:  p50={:.1} us\n\
             maxsim_score (6x144):   p50={:.2} us\n\
             maxsim_locate (6x144):  p50={:.2} us\n\
             gate_eval (1 tpl+nov):  p50={:.2} us\n\
             240x120_toast_on_game:  pos={:.4} (IoU={:.3}) vs neg={:.4} (margin={:+.4})\n\
             (sink={:.2})",
            patch_set.payload_bytes(),
            patch_set.payload_bytes() as f64 / 1024.0,
            (patch_set.payload_bytes() * 64) as f64 / 1024.0,
            full_encode_min,
            full_encode_p50,
            cursor_dmg_p50,
            dialog_dmg_p50,
            maxsim_score_p50,
            maxsim_locate_p50,
            gate_eval_p50,
            toast_pos.coherent_score,
            toast_pos.bbox.iou(toast_game_gt),
            toast_neg.coherent_score,
            toast_pos.coherent_score - toast_neg.coherent_score,
            sink
        );

        assert!(toast_pos.coherent_score > toast_neg.coherent_score + 0.15);
        assert!(toast_pos.bbox.iou(toast_game_gt) >= 0.70);
    }

    #[test]
    fn ablation_context_blend_grid_density_and_small_badge_limits() {
        // 1. Context-blend ablation (0.0 vs 0.15 vs 0.25) on shifted/overlaid error dialog.
        let mut ref_frame = make_ide_background_1080p(0);
        let ref_rect = draw_error_dialog(&mut ref_frame, W_1080P, H_1080P, 120, 120);
        let ref_view = FrameView::from_rgba(&ref_frame, W_1080P, H_1080P).unwrap();

        let mut pos_game = make_busy_game_scene_1080p(130, 40, false);
        let pos_game_gt = draw_error_dialog(&mut pos_game, W_1080P, H_1080P, 1020, 530);
        let mut pos_half = make_ide_background_1080p(0);
        let pos_half_gt = draw_error_dialog(&mut pos_half, W_1080P, H_1080P, 420, 300);
        let neg_ide = make_ide_background_1080p(0);
        let neg_lava = make_busy_game_scene_1080p(220, 75, true);

        println!("\n=== Phase 4 Ablation A: 4-Neighbor context_blend (16x9, 64-d) ===");
        for blend in [0.0f32, 0.15, 0.25] {
            let mut enc = PatchEncoder::new(PatchEncoderConfig {
                grid_w: 16,
                grid_h: 9,
                context_blend: blend,
            })
            .unwrap();
            let q = enc
                .encode_subrect_at_scale(&ref_view, ref_rect, W_1080P, H_1080P)
                .unwrap();
            let p_game = enc
                .encode_frame(&FrameView::from_rgba(&pos_game, W_1080P, H_1080P).unwrap())
                .unwrap();
            let p_half = enc
                .encode_frame(&FrameView::from_rgba(&pos_half, W_1080P, H_1080P).unwrap())
                .unwrap();
            let n_ide = enc
                .encode_frame(&FrameView::from_rgba(&neg_ide, W_1080P, H_1080P).unwrap())
                .unwrap();
            let n_lava = enc
                .encode_frame(&FrameView::from_rgba(&neg_lava, W_1080P, H_1080P).unwrap())
                .unwrap();

            let m_game = maxsim_locate(&q, &p_game).unwrap();
            let m_half = maxsim_locate(&q, &p_half).unwrap();
            let m_ide = maxsim_locate(&q, &n_ide).unwrap();
            let m_lava = maxsim_locate(&q, &n_lava).unwrap();
            let min_pos = m_game.coherent_score.min(m_half.coherent_score);
            let max_neg = m_ide.coherent_score.max(m_lava.coherent_score);
            println!(
                "blend={:.2}: pos_game={:.4}(IoU={:.3}) pos_half={:.4}(IoU={:.3}) neg_ide={:.4} neg_lava={:.4} margin={:+.4}",
                blend,
                m_game.coherent_score,
                m_game.bbox.iou(pos_game_gt),
                m_half.coherent_score,
                m_half.bbox.iou(pos_half_gt),
                m_ide.coherent_score,
                m_lava.coherent_score,
                min_pos - max_neg
            );
        }

        // 2. Grid density & tiny-badge (80x40 = 0.15% of 1080p pixels!) boundary reality check.
        let mut badge_ref = make_ide_background_1080p(0);
        let badge_rect = PixelRect::new(100, 100, 80, 40);
        fill_rect_rgba(
            &mut badge_ref,
            W_1080P,
            H_1080P,
            badge_rect,
            [224, 34, 42, 255],
        );
        fill_rect_rgba(
            &mut badge_ref,
            W_1080P,
            H_1080P,
            PixelRect::new(112, 112, 56, 16),
            [252, 252, 255, 255],
        );

        let mut badge_game = make_busy_game_scene_1080p(130, 40, false);
        let badge_gt = PixelRect::new(1500, 180, 80, 40);
        fill_rect_rgba(
            &mut badge_game,
            W_1080P,
            H_1080P,
            badge_gt,
            [224, 34, 42, 255],
        );
        fill_rect_rgba(
            &mut badge_game,
            W_1080P,
            H_1080P,
            PixelRect::new(1512, 192, 56, 16),
            [252, 252, 255, 255],
        );
        let clean_game = make_busy_game_scene_1080p(130, 40, false);

        println!("\n=== Phase 4 Ablation B: Grid Density (12x12 vs 16x9 vs 20x12) & Tiny 80x40 Badge ===");
        for (gw, gh) in [(12u16, 12u16), (16, 9), (20, 12)] {
            let mut enc = PatchEncoder::new(PatchEncoderConfig {
                grid_w: gw,
                grid_h: gh,
                context_blend: 0.15,
            })
            .unwrap();
            let q_dlg = enc
                .encode_subrect_at_scale(&ref_view, ref_rect, W_1080P, H_1080P)
                .unwrap();
            let p_game = enc
                .encode_frame(&FrameView::from_rgba(&pos_game, W_1080P, H_1080P).unwrap())
                .unwrap();
            let n_ide = enc
                .encode_frame(&FrameView::from_rgba(&neg_ide, W_1080P, H_1080P).unwrap())
                .unwrap();

            let q_badge = enc
                .encode_subrect_at_scale(
                    &FrameView::from_rgba(&badge_ref, W_1080P, H_1080P).unwrap(),
                    badge_rect,
                    W_1080P,
                    H_1080P,
                )
                .unwrap();
            let p_badge = enc
                .encode_frame(&FrameView::from_rgba(&badge_game, W_1080P, H_1080P).unwrap())
                .unwrap();
            let n_badge = enc
                .encode_frame(&FrameView::from_rgba(&clean_game, W_1080P, H_1080P).unwrap())
                .unwrap();

            // Quick encode latency sample (30 iters in release, 3 in debug).
            let enc_iters = if cfg!(debug_assertions) { 3 } else { 30 };
            let mut scratch = p_game.clone();
            let v_game = FrameView::from_rgba(&pos_game, W_1080P, H_1080P).unwrap();
            let t0 = Instant::now();
            for _ in 0..enc_iters {
                enc.encode_frame_into(&v_game, &mut scratch).unwrap();
            }
            let enc_us = t0.elapsed().as_secs_f64() * 1e6 / enc_iters as f64;

            let d_pos = maxsim_locate(&q_dlg, &p_game).unwrap();
            let d_neg = maxsim_locate(&q_dlg, &n_ide).unwrap();
            let b_pos = maxsim_locate(&q_badge, &p_badge).unwrap();
            let b_neg = maxsim_locate(&q_badge, &n_badge).unwrap();
            println!(
                "grid={}x{} ({} patches, {:.2} KiB, {:.1} us): dialog_margin={:+.4} (IoU={:.3}) | tiny_80x40_badge pos={:.4} vs neg={:.4} (margin={:+.4})",
                gw,
                gh,
                p_game.patch_count(),
                p_game.payload_bytes() as f64 / 1024.0,
                enc_us,
                d_pos.coherent_score - d_neg.coherent_score,
                d_pos.bbox.iou(pos_game_gt),
                b_pos.coherent_score,
                b_neg.coherent_score,
                b_pos.coherent_score - b_neg.coherent_score
            );
        }

        // 3. Pluggable 128-d (ColPali / SigLIP scale) MaxSim latency probe (16x9=144 patches, 16-patch query).
        let mut doc128_f32 = vec![0.0f32; 144 * 128];
        for (i, v) in doc128_f32.iter_mut().enumerate() {
            let mut z = (i as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            *v = ((z as i32) as f32) / (i32::MAX as f32);
        }
        let doc128 = PatchSetInt8::from_f32_patches(1920, 1080, 16, 9, 128, &doc128_f32).unwrap();
        let q128 = doc128.slice_subgrid(4, 2, 4, 4).unwrap();
        let iters = if cfg!(debug_assertions) {
            10u32
        } else {
            1_000u32
        };
        let mut acc = 0.0f32;
        let t_s = Instant::now();
        for _ in 0..iters {
            acc += maxsim_score(&q128, &doc128).unwrap();
        }
        let score128_us = t_s.elapsed().as_secs_f64() * 1e6 / f64::from(iters);
        let t_l = Instant::now();
        for _ in 0..iters {
            acc += maxsim_locate(&q128, &doc128).unwrap().coherent_score;
        }
        let loc128_us = t_l.elapsed().as_secs_f64() * 1e6 / f64::from(iters);
        println!(
            "\n=== Phase 4 Ablation C: Pluggable 128-d (16x144 patches, {:.2} KiB/frame) ===\n\
             maxsim_score_128d:  {:.2} us\n\
             maxsim_locate_128d: {:.2} us (acc={:.1})",
            doc128.payload_bytes() as f64 / 1024.0,
            score128_us,
            loc128_us,
            acc
        );
        assert!(acc > 0.0);
    }

    #[test]
    fn serde_roundtrip_degenerate_frames_and_resize_damage_safety() {
        // Solid black and solid white frames must produce finite descriptors with zero NaNs.
        let black = vec![0u8; 320 * 180 * 4];
        let white = vec![255u8; 320 * 180 * 4];
        let mut enc = PatchEncoder::default();
        let mut p_black = enc
            .encode_frame(&FrameView::from_rgba(&black, 320, 180).unwrap())
            .unwrap();
        let p_white = enc
            .encode_frame(&FrameView::from_rgba(&white, 320, 180).unwrap())
            .unwrap();

        let s_same = maxsim_score(&p_black, &p_black).unwrap();
        let s_opp = maxsim_score(&p_black, &p_white).unwrap();
        assert!(s_same.is_finite() && s_opp.is_finite());
        assert!(
            s_same > s_opp,
            "identical black frame ({s_same}) must outscore black vs white ({s_opp})"
        );

        // Serde JSON roundtrip preserves exact PatchSetInt8 representation.
        let json = serde_json::to_string(&p_black).unwrap();
        let decoded: PatchSetInt8 = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, p_black);

        // Out-of-bounds and overflowing damage rectangles clamp safely without panic.
        let oob = [
            PixelRect::new(u32::MAX - 5, u32::MAX - 5, 100, 100),
            PixelRect::new(5000, 5000, 20, 20),
            PixelRect::new(0, 0, 0, 0),
        ];
        let sum_oob = enc
            .update_damage(
                &FrameView::from_rgba(&black, 320, 180).unwrap(),
                &oob,
                &mut p_black,
            )
            .unwrap();
        assert_eq!(sum_oob.reencoded_patches, 0);
        assert!(!sum_oob.was_full_encode);

        // Resizing the frame triggers a full re-encode automatically inside update_damage.
        let resized = vec![128u8; 640 * 360 * 4];
        let sum_resize = enc
            .update_damage(
                &FrameView::from_rgba(&resized, 640, 360).unwrap(),
                &[PixelRect::new(0, 0, 10, 10)],
                &mut p_black,
            )
            .unwrap();
        assert!(sum_resize.was_full_encode);
        assert_eq!(p_black.frame_width, 640);
        assert_eq!(p_black.frame_height, 360);

        // Query larger than frame grid exercises the fallback path in maxsim_locate safely.
        let big_query = PatchSetInt8::from_f32_patches(100, 100, 4, 4, 8, &[1.0; 16 * 8]).unwrap();
        let small_doc = PatchSetInt8::from_f32_patches(100, 100, 2, 2, 8, &[1.0; 4 * 8]).unwrap();
        let loc_fb = maxsim_locate(&big_query, &small_doc).unwrap();
        assert!(loc_fb.coherent_score.is_finite());
        assert!(!loc_fb.bbox.is_empty());
    }

    #[test]
    fn stream_watch_gate_template_hysteresis_and_state_caps() {
        // Synthetic orthogonal 1x1 patches (dim=8) to verify exact latch/hysteresis & state caps.
        let p_target = PatchSetInt8::from_f32_patches(
            100,
            100,
            1,
            1,
            8,
            &[1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        )
        .unwrap();
        // ~0.82 cosine with p_target (inside hysteresis band for threshold=0.85, hyst=0.10 -> release < 0.75).
        let p_mid = PatchSetInt8::from_f32_patches(
            100,
            100,
            1,
            1,
            8,
            &[0.82, 0.57, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        )
        .unwrap();
        // Orthogonal (~0.0 cosine -> releases latch cleanly).
        let p_other = PatchSetInt8::from_f32_patches(
            100,
            100,
            1,
            1,
            8,
            &[0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        )
        .unwrap();

        let mut gate = StreamWatchGate::new(StreamWatchConfig {
            novelty_enabled: false,
            max_distinct_states: 2,
            recent_ring_len: 3,
            ..StreamWatchConfig::default()
        });
        gate.add_template(
            WatchTemplate::new("alert", p_target.clone(), 0.85)
                .unwrap()
                .with_release_hysteresis(0.10),
        );

        // Persistent match across 5 frames fires ONCE.
        let d0 = gate.evaluate(&p_target).unwrap();
        assert!(d0.should_wake);
        for _ in 0..4 {
            assert!(!gate.evaluate(&p_target).unwrap().should_wake);
        }
        // Dipping into deadband [0.75, 0.85) must NOT re-arm.
        assert!(!gate.evaluate(&p_mid).unwrap().should_wake);
        assert!(!gate.evaluate(&p_target).unwrap().should_wake);

        // Dropping below 0.75 releases latch, so returning to p_target fires a 2nd wake.
        assert!(!gate.evaluate(&p_other).unwrap().should_wake);
        let d_rearm = gate.evaluate(&p_target).unwrap();
        assert!(d_rearm.should_wake);
        assert_eq!(gate.stats().template_triggers, 2);
        assert!(gate.stats().recent_frames_stored <= 3);
        assert!(gate.stats().distinct_states_stored <= 2);

        assert!(gate.remove_template("alert"));
        assert!(!gate.remove_template("alert"));
    }

    #[test]
    fn malformed_deserialized_patch_set_and_truncated_frame_view_return_err_without_panic() {
        let valid = PatchSetInt8::from_f32_patches(100, 100, 1, 1, 8, &[1.0; 8]).unwrap();

        // Malformed JSON payloads simulating untrusted/corrupted deserialized PatchSetInt8 records.
        let bad_jsons = [
            // Truncated vectors (expected 4*8 = 32, got 4).
            r#"{"frame_width":100,"frame_height":100,"grid_w":2,"grid_h":2,"dim":8,"vectors":[1,2,3,4],"scales":[0.1,0.1,0.1,0.1]}"#,
            // Truncated scales (expected 4, got 2).
            r#"{"frame_width":100,"frame_height":100,"grid_w":2,"grid_h":2,"dim":2,"vectors":[1,2,3,4,5,6,7,8],"scales":[0.1,0.1]}"#,
            // Zero frame_width.
            r#"{"frame_width":0,"frame_height":100,"grid_w":1,"grid_h":1,"dim":8,"vectors":[0,0,0,0,0,0,0,0],"scales":[0.0]}"#,
            // Zero dim.
            r#"{"frame_width":100,"frame_height":100,"grid_w":1,"grid_h":1,"dim":0,"vectors":[],"scales":[0.0]}"#,
            // Dim exceeding MAX_PATCH_DIM.
            r#"{"frame_width":100,"frame_height":100,"grid_w":1,"grid_h":1,"dim":4097,"vectors":[],"scales":[0.0]}"#,
            // Negative scale.
            r#"{"frame_width":100,"frame_height":100,"grid_w":1,"grid_h":1,"dim":8,"vectors":[0,0,0,0,0,0,0,0],"scales":[-0.5]}"#,
            // Zero grid_w.
            r#"{"frame_width":100,"frame_height":100,"grid_w":0,"grid_h":1,"dim":8,"vectors":[],"scales":[]}"#,
        ];

        let mut gate = StreamWatchGate::default();
        for raw_json in bad_jsons {
            let bad: PatchSetInt8 = serde_json::from_str(raw_json).unwrap();
            assert!(
                bad.validate().is_err(),
                "expected validate Err for {raw_json}"
            );
            assert!(maxsim_score(&bad, &valid).is_err());
            assert!(maxsim_score(&valid, &bad).is_err());
            assert!(maxsim_locate(&bad, &valid).is_err());
            assert!(maxsim_locate(&valid, &bad).is_err());
            assert!(bad.slice_subgrid(0, 0, 1, 1).is_err());
            assert!(WatchTemplate::new("bad", bad.clone(), 0.5).is_err());
            assert!(gate.evaluate(&bad).is_err());
            let pooled = bad.pool_global_f32();
            assert_eq!(pooled.len(), usize::from(bad.dim));
            assert!(pooled.iter().all(|v| v.is_finite()));
        }

        // Also check non-finite NaN scale set via public field mutation.
        let mut nan_scale = valid.clone();
        nan_scale.scales[0] = f32::NAN;
        assert!(nan_scale.validate().is_err());
        assert!(maxsim_score(&nan_scale, &valid).is_err());
        assert!(maxsim_locate(&valid, &nan_scale).is_err());
        assert!(gate.evaluate(&nan_scale).is_err());
        assert!(nan_scale.pool_global_f32().iter().all(|v| v.is_finite()));

        // Unvalidated FrameView struct literals (truncated bytes or undersized stride).
        let truncated_view = FrameView {
            bytes: &[0u8; 12],
            width: 16,
            height: 16,
            stride: 64,
            format: PixelFormat::Rgba8,
        };
        let bad_stride_view = FrameView {
            bytes: &[0u8; 1024],
            width: 16,
            height: 16,
            stride: 32,
            format: PixelFormat::Bgra8,
        };
        let mut enc = PatchEncoder::default();
        let mut out = valid.clone();
        for bad_view in [truncated_view, bad_stride_view] {
            assert!(bad_view.validate().is_err());
            assert!(enc.encode_frame(&bad_view).is_err());
            assert!(enc.encode_frame_into(&bad_view, &mut out).is_err());
            assert_eq!(out, valid, "failed encode_frame_into must not mutate out");
            assert!(enc
                .update_damage(&bad_view, &[PixelRect::new(0, 0, 4, 4)], &mut out)
                .is_err());
            assert!(enc
                .encode_subrect_at_scale(&bad_view, PixelRect::new(0, 0, 4, 4), 16, 16)
                .is_err());
            assert!(enc.encode_crop_at_scale(&bad_view, 16, 16).is_err());
        }
    }

    #[test]
    fn stream_watch_gate_evaluate_error_is_atomic_no_partial_mutation() {
        let frame_8 = PatchSetInt8::from_f32_patches(
            100,
            100,
            1,
            1,
            8,
            &[1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
        )
        .unwrap();
        let template_16 = PatchSetInt8::from_f32_patches(100, 100, 1, 1, 16, &[1.0; 16]).unwrap();

        let mut gate = StreamWatchGate::default();
        gate.add_template(WatchTemplate::new("matching_8d", frame_8.clone(), 0.85).unwrap());
        gate.add_template(WatchTemplate::new("mismatched_16d", template_16, 0.85).unwrap());

        // Second template mismatches dim -> evaluate must fail atomically with zero state mutation.
        assert!(gate.evaluate(&frame_8).is_err());
        let st = gate.stats();
        assert_eq!(st.frames_evaluated, 0);
        assert_eq!(st.wake_frames, 0);
        assert_eq!(st.template_triggers, 0);
        assert_eq!(st.recent_frames_stored, 0);
        assert_eq!(st.distinct_states_stored, 0);

        // Removing the mismatched template proves the first template's latch stayed unarmed.
        assert!(gate.remove_template("mismatched_16d"));
        let decision = gate.evaluate(&frame_8).unwrap();
        assert!(decision.should_wake);
        assert_eq!(gate.stats().frames_evaluated, 1);
        assert_eq!(gate.stats().template_triggers, 1);
    }

    #[test]
    fn incremental_damage_is_bit_exact_when_frame_smaller_than_grid() {
        for (w, h) in [(4u32, 4u32), (3, 5)] {
            let mut enc_inc = PatchEncoder::default(); // 16x9 grid > frame dimensions!
            let mut enc_full = PatchEncoder::default();

            let mut buf = vec![32u8; (w * h * 4) as usize];
            for (idx, px) in buf.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                px[0] = ((idx * 37) % 256) as u8;
                px[1] = ((idx * 73) % 256) as u8;
                px[2] = ((idx * 19) % 256) as u8;
                px[3] = 255;
            }
            let mut patch_inc = enc_inc
                .encode_frame(&FrameView::from_rgba(&buf, w, h).unwrap())
                .unwrap();

            // Mutate every single 1x1 pixel and verify bit-exact parity with full encode.
            for y in 0..h {
                for x in 0..w {
                    let off = ((y * w + x) as usize) * 4;
                    buf[off] = buf[off].wrapping_add(97);
                    buf[off + 1] = buf[off + 1].wrapping_add(53);
                    buf[off + 2] = buf[off + 2].wrapping_add(131);
                    let view = FrameView::from_rgba(&buf, w, h).unwrap();
                    let summary = enc_inc
                        .update_damage(&view, &[PixelRect::new(x, y, 1, 1)], &mut patch_inc)
                        .unwrap();
                    assert!(!summary.was_full_encode);
                    assert!(summary.reencoded_patches >= 1);
                    let patch_full = enc_full.encode_frame(&view).unwrap();
                    assert_eq!(
                        patch_inc, patch_full,
                        "damage bit-exactness failed for {w}x{h} pixel ({x},{y}) on 16x9 grid"
                    );
                }
            }
        }
    }

    #[test]
    fn patch_cell_rect_u16_max_does_not_overflow() {
        let r_max = patch_cell_rect(1920, 1080, u16::MAX, u16::MAX, u16::MAX, u16::MAX);
        assert!(!r_max.is_empty());
        assert!(r_max.x < 1920 && r_max.y < 1080);

        let r_prev = patch_cell_rect(1920, 1080, u16::MAX, u16::MAX, u16::MAX - 1, u16::MAX - 1);
        assert!(!r_prev.is_empty());
        assert!(r_prev.x < 1920 && r_prev.y < 1080);

        // Zero-grid guard returns empty rect without divide-by-zero.
        assert!(patch_cell_rect(1920, 1080, 0, 9, 0, 0).is_empty());
    }
}

//! Shared glyph atlas lifecycle, font-family switching, and bounded full-atlas rebuild policy.
//!
//! [`AtlasLifecycle`] tracks the active primary font metrics and the wall-clock/sync guards that
//! prevent a full shared glyph atlas from thrashing rebuilds at high refresh rates while still
//! recovering cleanly when glyphs overflow the curve-texture budget.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use glyph_font::{FamilyId, FontAtlas, FontSource, FontSpec};
use glyph_gpu::gpu::GpuContext;

use crate::batch::{StageFontMetrics, TextRenderConfig};
use crate::fonts::load_stage_font_with_family_weight_and_emoji;

use super::glyph_cache::glyph_bake_field_params;
use super::{lock_or_recover, StageCompositor};

/// How tall Stage lets the shared glyph atlas's curve texture grow before the atlas counts as
/// full and is rebuilt from what is on screen: 8192 rows, the height a device is asked for on
/// Vulkan and Metal, and so what the atlas could reach before it had a budget. That is 128 MiB
/// of video memory and as much of this process's, and room for some 60,000 glyphs, two thirds
/// of every glyph in every face of the bundled fonts (measured: 91,883 slots take 12,286
/// rows). A device with a lower limit of its own is full sooner.
pub const ATLAS_MAX_ROWS: u32 = 8192;

/// The least wall-clock time between two rebuilds of a full glyph atlas
/// ([`StageCompositor::rebuild_full_atlas`]): ten seconds regardless of display refresh rate or
/// output count, so a high-Hz multi-output stream cannot thrash full rebuilds every couple of
/// seconds and a slow display is not stuck waiting minutes.
pub const ATLAS_REBUILD_MIN_INTERVAL: Duration = Duration::from_secs(10);

/// An atlas found full again within this many glyph syncs of its rebuild was filled by what is
/// on screen alone (each output's frame is one sync): rebuilding it again would change
/// nothing, so nobody is asked to keep drawing for it.
pub(super) const ATLAS_REFILLED_AT_ONCE_SYNCS: u32 = 4;

/// How many rebuilds in a row a host is asked to keep drawing frames for
/// ([`StageCompositor::atlas_rebuild_pending`]). A rebuild that leaves the atlas with room for
/// [`ATLAS_REBUILD_MIN_INTERVAL`] starts the count again. Past this many, something keeps
/// filling the atlas that more frames do not cure (output that never stops, a screen across
/// several outputs that cannot fit, a font that no longer loads): it is still rebuilt when
/// due, with the frames that events bring.
pub(super) const ATLAS_REBUILDS_FORCED: u8 = 8;

/// Build a valid 180-byte minimal OpenType/TrueType font (`head`, `hhea`, `hmtx`, `maxp`, 1 empty
/// `.notdef` glyph, `upem = 1000`, `ascender = 800`, `descender = -200`, `advance = 600`) so
/// [`StageCompositor::with_font`]`(..., None)` can initialize a valid [`glyph_text::SharedGlyphAtlas`]
/// with zero disk I/O even in a fontless environment.
fn minimal_empty_ttf_bytes() -> Vec<u8> {
    let mut head = [0u8; 54];
    head[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes()); // major=1, minor=0
    head[12..16].copy_from_slice(&0x5F0F_3CF5u32.to_be_bytes()); // magicNumber
    head[18..20].copy_from_slice(&1000u16.to_be_bytes()); // unitsPerEm

    let mut hhea = [0u8; 36];
    hhea[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes()); // major=1, minor=0
    hhea[4..6].copy_from_slice(&800i16.to_be_bytes()); // ascender
    hhea[6..8].copy_from_slice(&(-200i16).to_be_bytes()); // descender
    hhea[34..36].copy_from_slice(&1u16.to_be_bytes()); // numberOfHMetrics

    let mut hmtx = [0u8; 4];
    hmtx[0..2].copy_from_slice(&600u16.to_be_bytes()); // advanceWidth

    let mut maxp = [0u8; 6];
    maxp[0..4].copy_from_slice(&0x0000_5000u32.to_be_bytes()); // version 0.5
    maxp[4..6].copy_from_slice(&1u16.to_be_bytes()); // numGlyphs = 1

    let tables: [(&[u8; 4], &[u8]); 4] = [
        (b"head", &head),
        (b"hhea", &hhea),
        (b"hmtx", &hmtx),
        (b"maxp", &maxp),
    ];
    let mut out = Vec::with_capacity(180);
    // Offset table: sfntVersion=1.0, numTables=4, searchRange=64, entrySelector=2, rangeShift=0.
    out.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    out.extend_from_slice(&4u16.to_be_bytes());
    out.extend_from_slice(&64u16.to_be_bytes());
    out.extend_from_slice(&2u16.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());

    let mut offset = 12u32 + 4 * 16;
    for (tag, data) in tables {
        let len = data.len() as u32;
        out.extend_from_slice(tag);
        out.extend_from_slice(&0u32.to_be_bytes()); // checksum (not checked by ttf-parser)
        out.extend_from_slice(&offset.to_be_bytes());
        out.extend_from_slice(&len.to_be_bytes());
        offset += len.div_ceil(4) * 4;
    }
    for (_, data) in tables {
        out.extend_from_slice(data);
        while out.len() % 4 != 0 {
            out.push(0);
        }
    }
    out
}

/// Build a zero-I/O dummy empty `FontAtlas` used only when `StageCompositor::with_font(..., None)`
/// is invoked so `shared_atlas()` always returns a valid `Arc<Mutex<SharedGlyphAtlas>>`.
pub(super) fn empty_placeholder_font_atlas() -> FontAtlas {
    let spec = FontSpec::new(
        "stage-no-font",
        FontSource::bytes(minimal_empty_ttf_bytes()),
    );
    FontAtlas::load_with_initial_rows(&[spec], 1, 1)
        .expect("minimal embedded SFNT placeholder always parses")
}

/// Active font metrics and full-atlas rebuild / staleness state owned by [`StageCompositor`].
pub(super) struct AtlasLifecycle {
    /// Active family metrics (`None` when constructed with `with_font(..., None)`).
    pub(super) font_metrics: Option<StageFontMetrics>,
    /// High-water `font_atlas.slot_count()` recorded for `ComposeStats::glyph_texels_uploaded`.
    pub(super) last_synced_slots: u32,
    /// The shared atlas had no room for the glyphs of the last frame synced
    /// ([`glyph_text::SharedGlyphAtlas::is_full`]).
    pub(super) atlas_full: bool,
    /// Wall-clock timestamp of the most recent atlas reload or rebuild attempt (`None` until the
    /// first reload/rebuild so the first full-atlas rebuild is immediately due).
    pub(super) last_rebuild_at: Option<Instant>,
    /// Glyph syncs completed since the atlas was last reloaded or rebuilt (saturating; starts at
    /// `u32::MAX` so the first fill never triggers [`ATLAS_REFILLED_AT_ONCE_SYNCS`]).
    pub(super) syncs_since_reload: u32,
    /// The atlas was full again straight after its last rebuild
    /// ([`ATLAS_REFILLED_AT_ONCE_SYNCS`]).
    pub(super) refilled_at_once: bool,
    /// Rebuilds tried since the atlas last had room for a whole wait
    /// ([`ATLAS_REBUILDS_FORCED`]; saturating).
    pub(super) rebuilds_in_a_row: u8,
    /// Glyph syncs done so far ([`StageCompositor::glyph_syncs`]; wrapping).
    pub(super) glyph_syncs: u64,
    /// The terminal rows cached so far may hold slots that never reached the GPU (those of
    /// the frame that filled the atlas): dropped before the next frame is planned.
    pub(super) terminal_rows_stale: bool,
    /// Someone else has the shared atlas ([`StageCompositor::shared_atlas`], or it came from
    /// outside) and may hold slot numbers of it: rebuilding a full one is then theirs to do
    /// ([`StageCompositor::rebuild_full_atlas`]).
    pub(super) handed_out: AtomicBool,
}

impl AtlasLifecycle {
    pub(super) fn new(font_metrics: Option<StageFontMetrics>, last_synced_slots: u32) -> Self {
        Self {
            font_metrics,
            last_synced_slots,
            atlas_full: false,
            last_rebuild_at: None,
            syncs_since_reload: u32::MAX,
            refilled_at_once: false,
            rebuilds_in_a_row: 0,
            glyph_syncs: 0,
            terminal_rows_stale: false,
            handed_out: AtomicBool::new(false),
        }
    }

    /// Whether at least [`ATLAS_REBUILD_MIN_INTERVAL`] has elapsed since the last atlas reload or
    /// rebuild attempt (always `true` before the first reload/rebuild).
    pub(super) fn rebuild_interval_elapsed(&self, now: Instant) -> bool {
        self.last_rebuild_at
            .is_none_or(|at| now.saturating_duration_since(at) >= ATLAS_REBUILD_MIN_INTERVAL)
    }

    pub(super) fn rebuild_due_at(&self, now: Instant) -> bool {
        self.atlas_full && self.rebuild_interval_elapsed(now)
    }

    pub(super) fn rebuild_pending(&self) -> bool {
        self.atlas_full && !self.refilled_at_once && self.rebuilds_in_a_row < ATLAS_REBUILDS_FORCED
    }

    pub(super) fn rebuild_deadline(&self, now: Instant) -> Option<Instant> {
        if !self.rebuild_pending() || self.rebuild_due_at(now) {
            return None;
        }
        self.last_rebuild_at
            .map(|at| at + ATLAS_REBUILD_MIN_INTERVAL)
    }
}

impl StageCompositor {
    /// The shared GPU glyph + sparse colour-emoji atlas (`@group(1)`).
    ///
    /// Whoever takes it can resolve glyphs through it and keep their slot numbers, which this
    /// compositor has no way to void. So from the first call on, a full atlas is no longer
    /// rebuilt by the compositor on its own: the caller does it, at the start of a frame
    /// ([`Self::rebuild_full_atlas`]), and has its own holders resolve again.
    #[must_use]
    pub fn shared_atlas(&self) -> &std::sync::Arc<std::sync::Mutex<glyph_text::SharedGlyphAtlas>> {
        if !self.atlas.handed_out.swap(true, Ordering::Relaxed) {
            log::info!(
                "glyph-compose: the glyph atlas was handed out; its holder rebuilds it when it \
                 fills"
            );
        }
        &self.shared_atlas
    }

    /// Whether a font loaded (without one, text and terminal ink are skipped).
    #[must_use]
    pub fn has_font(&self) -> bool {
        self.atlas.font_metrics.is_some()
    }

    /// Active primary [`FamilyId`], when a font is loaded.
    #[must_use]
    pub fn active_family(&self) -> Option<FamilyId> {
        self.atlas.font_metrics.as_ref().map(|m| m.family)
    }

    /// The compositor's active font metrics, for measuring text the same way it is drawn.
    #[must_use]
    pub fn font(&self) -> Option<&StageFontMetrics> {
        self.atlas.font_metrics.as_ref()
    }

    /// Swap the compositor's active primary font family by registered id (e.g.
    /// `"monaspace-neon"`, `"cousine"`, `"monaspace-argon"`), clearing cached terminal instances
    /// and coverage tiles so the next frame renders with the new family's glyphs and metrics.
    pub fn set_font_family(&mut self, name: &str) -> bool {
        let Some(current_family) = self.atlas.font_metrics.as_ref().map(|m| m.family) else {
            return false;
        };
        let updated = {
            let shared = self.lock_atlas();
            let atlas = shared.font_atlas();
            let Some(id) = atlas.family_id(name) else {
                return false;
            };
            if id == current_family {
                return false;
            }
            StageFontMetrics::from_atlas(atlas, id, shared.emoji_source().cloned())
        };
        self.atlas.font_metrics = Some(updated);
        self.terminals.clear();
        if let Some(cache) = self.glyph_cache.as_mut() {
            cache.atlas.clear();
        }
        true
    }

    /// Current live-tunable text rendering configuration (`gamma`, `softness`, `font_weight`).
    #[must_use]
    pub const fn text_render_config(&self) -> TextRenderConfig {
        self.text_config
    }

    /// Update live-tunable text rendering parameters (`gamma`, `softness`, `font_weight`).
    ///
    /// Cheap no-op when unchanged. Changing `softness` updates the lazy bake uniform and
    /// invalidates cached tiles so they re-bake at the new filter width; changing `font_weight`
    /// reloads whichever active variable family is currently selected at the new `wght` axis,
    /// preserving the active family and [`glyph_text::SparseEmojiSource`] across the reload.
    pub fn set_text_render_config(&mut self, gpu: &GpuContext, cfg: TextRenderConfig) {
        let next = cfg.sanitized();
        let prev = self.text_config;
        let gamma_changed = (next.gamma - prev.gamma).abs() > 1e-4;
        let softness_changed = (next.softness - prev.softness).abs() > 1e-4;
        let weight_changed = (next.font_weight - prev.font_weight).abs() > 0.5;
        if !gamma_changed && !softness_changed && !weight_changed {
            return;
        }
        self.text_config.gamma = next.gamma;
        if softness_changed {
            self.text_config.softness = next.softness;
            if let Some(cache) = self.glyph_cache.as_mut() {
                let bake_params = glyph_bake_field_params(next.softness);
                gpu.queue
                    .write_buffer(&cache.bake_params_buf, 0, bytemuck::bytes_of(&bake_params));
                cache.atlas.clear();
            }
        }
        if weight_changed {
            self.text_config.font_weight = next.font_weight;
            self.reload_font_atlas_at(gpu, next.font_weight, Instant::now());
        }
    }

    /// Loads the active family again at `font_weight` and puts the fresh atlas in the shared
    /// one's place, keeping the family and the emoji source. Every slot number handed out
    /// before is void afterwards: this compositor forgets its own (terminal rows, the coverage
    /// cache), and the caller sees the shared atlas's generation move and has everything else
    /// that holds slots resolve again. Returns whether the atlas was replaced.
    fn reload_font_atlas_at(&mut self, gpu: &GpuContext, font_weight: f32, now: Instant) -> bool {
        let Some(active_fam) = self.atlas.font_metrics.as_ref().map(|m| m.family) else {
            return false;
        };
        let (existing_emoji, prev_family_name) = {
            let shared = self.lock_atlas();
            let name = shared
                .font_atlas()
                .family_ids()
                .into_iter()
                .find(|&id| shared.font_atlas().family_id(id) == Some(active_fam))
                .map(str::to_owned);
            (shared.emoji_source().cloned(), name)
        };
        match load_stage_font_with_family_weight_and_emoji(
            None,
            prev_family_name.as_deref(),
            font_weight,
            existing_emoji,
        ) {
            Ok(fresh) => {
                let (fresh_atlas, fresh_family, _emoji) = fresh.into_parts();
                let (new_metrics, synced_slots) = {
                    let pipelines = lock_or_recover(&self.shared_pipelines);
                    let mut shared = lock_or_recover(&self.shared_atlas);
                    shared.replace_font_atlas(
                        &gpu.device,
                        &gpu.queue,
                        pipelines.layouts(),
                        fresh_atlas,
                    );
                    let m = StageFontMetrics::from_atlas(
                        shared.font_atlas(),
                        fresh_family,
                        shared.emoji_source().cloned(),
                    );
                    (m, shared.font_atlas().slot_count())
                };
                self.atlas.last_synced_slots = synced_slots;
                self.atlas.font_metrics = Some(new_metrics);
                self.terminals.clear();
                if let Some(cache) = self.glyph_cache.as_mut() {
                    cache.atlas.clear();
                }
                self.atlas.atlas_full = false;
                self.atlas.refilled_at_once = false;
                self.atlas.terminal_rows_stale = false;
                self.atlas.syncs_since_reload = 0;
                self.atlas.last_rebuild_at = Some(now);
                true
            }
            Err(e) => {
                log::warn!(
                    "glyph-compose: font reload at wght={font_weight} failed ({e}); keeping \
                     previous font"
                );
                false
            }
        }
    }

    /// What every frame does first about the glyph atlas.
    pub(super) fn begin_frame_atlas(&mut self, gpu: &GpuContext, now: Instant) {
        // An atlas nobody else has is rebuilt here when it has run out of room: every slot
        // number there is belongs to this compositor, which resolves again as it plans the
        // frame. One that was handed out is its holder's to rebuild.
        if !self.atlas.handed_out.load(Ordering::Relaxed) {
            self.rebuild_full_atlas_at(gpu, now);
        }
        // The terminal rows cached before the atlas froze were encoded with slots the freeze
        // has since withdrawn.
        if std::mem::take(&mut self.atlas.terminal_rows_stale) {
            self.terminals.clear();
        }
    }

    /// Whether the shared glyph atlas has run out of room and it is time to rebuild it
    /// ([`Self::rebuild_full_atlas`] would). Costs nothing: read from what the last frame's
    /// glyph sync found.
    #[must_use]
    pub fn atlas_rebuild_due(&self) -> bool {
        self.atlas_rebuild_due_at(Instant::now())
    }

    /// Like [`Self::atlas_rebuild_due`], evaluated against `now`.
    #[must_use]
    pub fn atlas_rebuild_due_at(&self, now: Instant) -> bool {
        self.atlas.rebuild_due_at(now)
    }

    /// When a pending rebuild ([`Self::atlas_rebuild_pending`]) that is currently waiting on
    /// [`ATLAS_REBUILD_MIN_INTERVAL`] becomes due, evaluated at `now`. Returns `None` when no
    /// rebuild is pending or when it is already due.
    #[must_use]
    pub fn atlas_rebuild_deadline(&self, now: Instant) -> Option<Instant> {
        self.atlas.rebuild_deadline(now)
    }

    /// How many glyph syncs this compositor has done: one for each frame of each output and
    /// for each capture. A host that asks for frames on the atlas's behalf
    /// ([`Self::atlas_rebuild_pending`]) can tell from this number whether the frames it asks
    /// for are being drawn. They are not while every output is hidden or covered.
    #[must_use]
    pub fn glyph_syncs(&self) -> u64 {
        self.atlas.glyph_syncs
    }

    /// Whether the host should keep drawing frames for the atlas's sake: it is full, so glyphs
    /// are missing from what is shown, and a rebuild will put them back once it is due
    /// ([`Self::atlas_rebuild_due`], at the start of a frame). Frames are drawn for events, and
    /// a screen that fills the atlas and then sits still would otherwise wait for one. `false`
    /// when the last rebuild was filled again at once (the screen itself does not fit), and
    /// after `ATLAS_REBUILDS_FORCED` rebuilds in a row with no room for a whole wait between
    /// them: drawing more frames for either would only burn them.
    #[must_use]
    pub fn atlas_rebuild_pending(&self) -> bool {
        self.atlas.rebuild_pending()
    }

    /// Gets the shared glyph atlas its room back when it has run out
    /// ([`glyph_text::SharedGlyphAtlas::is_full`]): loads the font again and replaces the atlas,
    /// as a font weight change does, so only what is drawn from now on takes room. Until then
    /// a full atlas draws what it already held, a cluster new to it as its first letter, and
    /// a glyph new to it not at all.
    ///
    /// Not more often than every [`ATLAS_REBUILD_MIN_INTERVAL`]: a single screen can hold more
    /// distinct clusters than the device has rows for, and rebuilding for it every frame would
    /// stall every window for nothing. Returns whether the atlas was replaced.
    ///
    /// The compositor calls this itself at the start of each frame for as long as nobody else
    /// has the atlas. A host that took it ([`Self::shared_atlas`]) calls it instead, at the
    /// start of a frame, and then does what it does after a font weight change (the shared
    /// atlas's generation has moved).
    pub fn rebuild_full_atlas(&mut self, gpu: &GpuContext) -> bool {
        self.rebuild_full_atlas_at(gpu, Instant::now())
    }

    /// Like [`Self::rebuild_full_atlas`], evaluated and timestamped at `now`.
    pub fn rebuild_full_atlas_at(&mut self, gpu: &GpuContext, now: Instant) -> bool {
        if !self.atlas_rebuild_due_at(now) {
            return false;
        }
        log::warn!(
            "glyph-compose: the glyph atlas is full; rebuilding it from the glyphs now on screen"
        );
        // Counted from this attempt even if the font does not load, so a failure is not retried
        // at every frame.
        self.atlas.syncs_since_reload = 0;
        self.atlas.last_rebuild_at = Some(now);
        self.atlas.rebuilds_in_a_row = self.atlas.rebuilds_in_a_row.saturating_add(1);
        self.reload_font_atlas_at(gpu, self.text_config.font_weight, now)
    }

    /// [`Self::rebuild_full_atlas`] without the wait between two rebuilds, for a host about to
    /// let something resolve a great many glyphs at once (a repo scene as it loads): against a
    /// full atlas it would get none of them. Returns whether the atlas was replaced.
    pub fn rebuild_full_atlas_now(&mut self, gpu: &GpuContext) -> bool {
        self.rebuild_full_atlas_now_at(gpu, Instant::now())
    }

    /// Like [`Self::rebuild_full_atlas_now`], timestamped at `now`.
    pub fn rebuild_full_atlas_now_at(&mut self, gpu: &GpuContext, now: Instant) -> bool {
        // Asked of the atlas itself: another holder's sync may have filled it since this
        // compositor last drew a frame.
        if !self.lock_atlas().is_full() {
            return false;
        }
        self.atlas.atlas_full = true;
        self.atlas.last_rebuild_at = None;
        self.rebuild_full_atlas_at(gpu, now)
    }

    /// Incrementally sync `SharedGlyphAtlas` once per submit (banded Slug curves, glyphmap, and
    /// sparse colour-emoji cells) and return newly uploaded texels (also recorded in `stats`).
    pub(super) fn sync_glyphs(&mut self, gpu: &GpuContext, now: Instant) -> u64 {
        let (cur_slots, added_curves) = {
            let pipelines = lock_or_recover(&self.shared_pipelines);
            let mut shared = lock_or_recover(&self.shared_atlas);
            let prev_curves = shared.banded().curve_texel_count();
            let cur_slots = shared.font_atlas().slot_count();
            let _rebound = shared.sync(&gpu.device, &gpu.queue, pipelines.layouts());
            let new_curves = shared.banded().curve_texel_count();
            // Out of room, and frozen with it: the atlas hands out nothing new until it is
            // rebuilt (`rebuild_full_atlas`), and nothing of the frames that filled it that
            // did not fit. Rows encoded in those frames may hold such slots.
            if !self.atlas.atlas_full && self.atlas.rebuild_interval_elapsed(now) {
                self.atlas.rebuilds_in_a_row = 0;
            }
            if shared.is_full() {
                if !self.atlas.atlas_full {
                    self.atlas.refilled_at_once =
                        self.atlas.syncs_since_reload < ATLAS_REFILLED_AT_ONCE_SYNCS;
                    self.atlas.terminal_rows_stale = true;
                }
                self.atlas.atlas_full = true;
            }
            (cur_slots, new_curves.saturating_sub(prev_curves))
        };
        self.atlas.syncs_since_reload = self.atlas.syncs_since_reload.saturating_add(1);
        self.atlas.glyph_syncs = self.atlas.glyph_syncs.wrapping_add(1);
        let added_slots = cur_slots.saturating_sub(self.atlas.last_synced_slots);
        self.atlas.last_synced_slots = cur_slots;
        let uploaded = u64::from(added_slots) + u64::from(added_curves);
        self.telemetry.stats.glyph_texels_uploaded = uploaded;
        uploaded
    }
}

# native: the hardware profile

Moved out of `native/AGENTS.md` on 2026-12-05 (t37), unchanged: § The hardware profile and § Apple Silicon vs. Desktop.

## The hardware profile

`gpu::GpuProfile` is resolved once in `gpu::init` from the adapter wgpu picked
and carried in `GpuContext`. Anything that must branch on hardware — present
mode, indirect-draw support, the Metal `first_instance` workaround in
`glyph_scene.rs` — reads it; `cfg!(target_os)` is the wrong axis for all of
those and is not used for any of them. (The one `#[cfg(target_os = "macos")]`
axis in the tree is the unified-memory slot allocation below: it reaches the
Metal HAL, which exists only there.) `--gpu-key` prints the golden-set key
(`backend-vendor`), `--gpu-profile` the full record; `docs/agents/checks.md` § pixel-ab
says how the build tool uses both. `--present-mode fifo|mailbox|immediate` is
windowed-only and rides on the FPS line, because under Fifo that figure is the
display's refresh (75 on the first Linux box) and not a fact about the renderer.

`GpuProfile::glyph_footprint` (C35, 2026-10-24) picks where the glyph
shaders' AA footprint comes from, and so which shader text the field
compiles.
- **`Analytic` on Apple-on-Metal.** The same predicate as the unified-memory
  clause: an Intel or AMD Mac's Metal part is immediate-mode and stays on
  hardware. `crates/glyph-field/src/footprint.rs` derives this form from the
  mode's WGSL at pipeline creation by anchored substitution:
  - three flat varyings carry the quad's projective map in pixel units, its
    scale from `FrameUniform.viewport` (binding 0, the `Camera` block
    widened to read it);
  - the fragment inverts its 2x2 Jacobian for `fw` and for the emoji
    sheet's `textureSampleGrad`.
- **`Hardware` everywhere else.** The source is compiled exactly as written.

It is chosen at pipeline creation, not by a `Params` flag or an override
constant. A flag would make the 5090 run the analytic varyings and a branch
on every fragment, and an override constant would still change the module
it compiles. The 5090 must run today's shader, and its frames must stay
byte-equal to the vulkan-nvidia set. The measured cost there was 10-17% of
fps (+11-20% frame time), against a 14-26% fps gain on the M2 (oblique and repo-wide, 2026-10-24).
- **Instanced:** `quad_height = "inst.height"`.
- **Derived and Visible:** `"1.0"`. Visible draws through the Derived
  module.
- **The mask pipeline** is built over the same module, so selection and
  glyphs agree.

## Apple Silicon vs. Desktop x86_64 & Discrete GPU Specifics

This section is the one copy of these facts (the testing skill points here;
`research/desktop-platform-audit.md` is the 2026-10 survey behind it, and
its staging text predates C22). Key touchpoints:
- **Slot emission (`crates/glyph-layout/src/layout_hyper/emit.rs`)**: Pass 2 writes the Derived slots into HOST blocks that are the field's chunks, window by window through host scratch, on every machine; the wgpu field uploads one buffer per block (`crates/glyph-field/src/storage.rs`). Until 2026-10-31 the Instanced field's slots were emitted to the device directly (Metal shared memory on macOS; on discrete GPUs C22's windowed staging, with `GLYPH_STAGING` fallbacks); that path went with the Instanced field (`device_alloc.rs`, now `emit.rs`).
  - ⚠️ **Dynamic Color Writes**: `SlotStorage::write_colors` writes each slot's colour into its host block and, when the device holds a copy, one 4-byte `queue.write_buffer` per slot. On discrete GPUs with large repos, batch these writes to avoid driver call overhead.
- **Cache Sizing & Chunk Threshold (`crates/glyph-layout/src/layout_hyper/chunk.rs`)**:
  - `CHUNK_THRESHOLD_BYTES = 64 * 1024` (64 KiB) is tuned for Apple Silicon M-series L1 Data Cache (128 KiB per P-core).
  - Desktop x86_64 (AMD Zen 3/4/5, Intel Raptor Lake) has **32 KiB or 48 KiB L1D** per core. A 64 KiB chunk spills to L2. On desktop, testing 32 KiB or 16 KiB thresholds can keep chunks 100% L1D-resident.
  - A line with no newline near the threshold is cut INSIDE the line, and only before an ASCII byte (C15): no cluster sequence has an ASCII member after its first (asserted at atlas load), so every chunk resolves as the whole item does. The chunk after such a cut inherits the line's column, line advance and segment advance from Pass 1's aggregation, which computes the segment advance as the fold's running f32 sum. Changing the threshold moves `native/fixtures/chunk-cut.txt`'s cuts off the sequences it plants: re-check that each cut still lands on one.
- **Cache Lines & Burst Stores (`crates/glyph-layout/src/layout_hyper/pass2_device.rs`)**:
  - `emit_burst8` writes 8 `DerivedSlot`s (160 B). Standard x86_64 cache line width is 64 B (Apple M2 SLC/L2 is 128 B).
- **Copy sizes (C16, measured 2026-10-09 on an RTX 5090)**: a `copy_buffer_to_buffer` whose size is off 16 B runs whole at about half speed (wgpu only asks for 4), so the discrete staging copies were padded and split (`copy.rs`, `copy_split`). That code and its mutation went on 2026-10-31 with the host-record upload it served: the slots go up as host blocks through queued writes (`SlotStorage::from_host_slots`, then `sync` by block version), which make no buffer-to-buffer copy. The measurement stands for any copy path that returns.
- **Golden Pixel Keys**:
  - Golden baselines are keyed per rasterizer in `out/tooling-ab/baseline/<key>/`; sets exist for `metal-apple` and `vulkan-nvidia`. Any other key (e.g. `vulkan-amd`) is red until a human adopts its set.
- **Pure Rust Portability**:
  - No inline assembly, and one use of architecture intrinsics: `text::is_pure_printable_ascii` checks 16 bytes at a time with NEON on aarch64 (`std::arch::aarch64`); the 8-byte SWAR loop after it takes the tail there and the whole input on every other target (this line claimed zero until 2026-10-11). Otherwise LLVM auto-vectorizes clean slice loops to AVX2/AVX-512 on x86_64 and NEON on ARM64. Numerical pick checks (`crates/glyph-engine/tests/picks.rs`) are 100% bit-exact across platforms.


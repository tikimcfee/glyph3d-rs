# Unified Glyph Field — `vulkan-nvidia` Golden Re-Baseline (2026-12-19)

Deliberate re-adoption of the 9 moved `out/tooling-ab/baseline/vulkan-nvidia/*.png` golden views (`demo.png` stayed byte-equal; `ADAPTER.txt` is unchanged: Vulkan, NVIDIA GeForce RTX 5090, driver `620.73.04`). The `metal-apple` baseline set is untouched and waits for re-adoption on Apple hardware.

## Why the Baselines Moved

Stage (`glyph-compose`, `glyph-host`) and the 3D engine (`glyph-engine`, `glyph3d-native`) now share a single 3-bind-group `DerivedField` shader (`crates/glyph-field-derived/shaders/glyph_field_derived.wgsl`), one `DerivedPipelines` cache, and one runtime `SharedGlyphAtlas` (`FontAtlas` + `SparseEmojiTexture`), retiring `stage_cells.wgsl`, `EmojiLevels`, `emoji-sheet.cache`, and `AtlasGpu`.

Pixels changed deliberately across the 9 text/emoji/repo views due to:

1. **4×4 banded 2×2 Lengyel Slug evaluation with tight glyph bounding boxes** — replaces the legacy unbanded single-sample Slug coverage loop and reduces edge ringing/moiré on oblique text.
2. **Isotropic Euclidean footprint `fw`** — computes a direction-independent screen-space footprint across oblique quads, cleaning up the receding depth fan in `repo-back-oblique.png`.
3. **Exact IEC 61966-2-1 sRGB EOTF** — replaces approximate gamma decoding when compositing antialiased glyph edges.
4. **Runtime `FontAtlas` + `SparseEmojiTexture`** — supplies runtime outline fallback for codepoints missing from the static sheet (rendering crisp outlines on the `nocell` row `⬝ ⬦ ⬧` in `emoji.png` instead of blank cells) and keeps color emojis crisp and untinted via lazy sparse mipmapped decoding.

## Per-View Summary (`vulkan-nvidia` Before -> After)

All 10 freshly rendered views were visually verified before adoption:

| View | Mean Δ | Max Δ | Pixels Δ > 16 | Visual Assessment |
|---|---:|---:|---:|---|
| `demo.png` | `0.0000` | `0` | `0` (`0.000%`) | Byte-equal (unchanged) |
| `repo-wide.png` | `0.0531` | `125` | `150` (`0.009%`) | Edge refinement; `wide.txt` 2,499 wraps intact |
| `repo-down.png` | `0.0887` | `68` | `897` (`0.056%`) | Edge refinement across row-per-wrap layout |
| `repo-zoom.png` | `0.1094` | `44` | `3,567` (`0.223%`) | Sharper 2×2 Lengyel glyph outlines |
| `repo-highlight.png` | `0.0847` | `51` | `4,937` (`0.309%`) | Highlight spans intact; IEC sRGB edge AA |
| `repo-cluster.png` | `0.1763` | `52` | `10,047` (`0.628%`) | Sequence clusters sharp and untinted |
| `emoji-cluster.png` | `0.2059` | `44` | `10,702` (`0.669%`) | Unified `SparseEmojiTexture` clusters crisp |
| `text.png` | `0.2062` | `55` | `11,022` (`0.689%`) | Edge AA + exact sRGB EOTF |
| `emoji.png` | `0.6958` | `138` | `23,543` (`1.471%`) | Improvement: `nocell` symbols (`⬝ ⬦ ⬧`) now render via runtime `FontAtlas` fallback |
| `repo-back-oblique.png` | `2.2637` | `138` | `112,298` (`7.019%`) | Improvement: visibly less moiré on oblique `wide.txt` depth fan |

## Measured Before / After Metrics

### Shared Atlas VRAM
- **Boot `SharedGlyphAtlas::gpu_bytes()`:** `98,340 B` (**96.0 KiB**) vs ~361 MiB per legacy renderer (**~3,850× reduction**).
- **Combined Stage + `WorldFieldHost` + `Scene3DProvider` (`ASCII` + `CJK` + color emojis/ZWJ/VS16/skin-tone + `g-pick-repo` 407,133 slots):** `1,643,552 B` (**1.57 MiB**, 6 sparse emoji cells decoded) vs ~1,110 MiB across three legacy renderers (**~707× reduction**).
- **Stage `SharedGlyphAtlas` (ASCII + CJK + 7 emojis):** `1,578,016 B` (**1.50 MiB**); desktop `CachedAtlas` stays lazily unallocated (`0 B` VRAM, 0 bake/cache pipelines) until explicitly requested.

### Incremental Uploads & Zero-Copy Rebuilds
- **Stage 1 dirty 120-col terminal row (`120×40`):** `2,400 B` (`120 × 20 B` slots) vs `96,000 B` full terminal / `5.24 MiB` legacy.
- **Stage titlebar / `content.xy` shift:** `0 B` slot upload, `80 B` `ItemParamsGpu` update (0 fill re-uploads).
- **`glyph-engine` dirty sub-range edit (`g-pick-repo/alpha.rs`):** `1,340 B` vs `5,242,880 B` (`5.00 MiB`) full block before (**3,912× reduction**, `0.026%`).
- **Scene / host rebuild (`relayout`, `WorldFieldHost` revision rebuild, `+Repo` close/reopen, second `GlyphRenderer::new_shared`):** `0 B` atlas re-upload (`SharedGlyphAtlas::generation()` unchanged) vs ~361 MiB legacy full re-upload per rebuild. Per-format composite pipeline caching eliminates `WorldFieldHost`'s duplicate `offscreen_renderer`.
- **`ChunkRanges` & `allocate_group_row`:** `O(chunks + ranges)` zero-alloc per-frame `pairs()` and amortized `O(1)` group row lookup.

### Oracles & Backend Parity
- **`pick-oracle`:** PASS — 28/28 scripted picks and pixel-ray round trips (including `wide.txt` and `emoji-view.txt`).
- **`hyper-oracle`:** PASS — all 4 runs bit-exact (`1,344,746` + `1,497,095` + `411,950` + `4,478` device slots across 42 corpora / 74 items; `18|12|2` `DerivedSlot.w2` packing preserves `WRAP_MAX = 4095`).
- **GLES 3.1 zero-storage-buffer parity:** `0` storage buffers (`naga` `Capabilities::empty()`), `mean = 0.0000`, `max = 0` vs desktop across 1280×800 full-window Stage renders in both `AnalyticSlug` and `CachedAtlas`; `SHAPE_MODE_HARD_RECT` translucent selection has 0 seam pixels.

## Verification

Verified on this baseline adoption with:
- `./tools/gpu-run.sh cargo nextest run --workspace` (including `glyph::private_names` 0 hits)
- `cargo test --workspace --doc`
- `cargo clippy --workspace --all-targets -- -D warnings`
- `cargo fmt --all --check`
- `cargo glyph gate cargo-doc`
- `cargo glyph gate cargo-check-no-ui`
- `cargo glyph test corpus`
- `./tools/gpu-run.sh cargo glyph test render` (`pick-oracle`, `hyper-oracle`, and `pixel-ab` 10/10 byte-equal on `vulkan-nvidia`)

# Default `z_wrap_spacing` 0.15 → 0.5 — `vulkan-nvidia` Golden Re-Baseline (2026-12-19)

Deliberate re-adoption of the 3 moved `out/tooling-ab/baseline/vulkan-nvidia/*.png` golden views (`repo-wide.png`, `repo-down.png`, `repo-back-oblique.png`). The other 7 `vulkan-nvidia` views stayed byte-equal (`demo.png`, `text.png`, `repo-zoom.png`, `emoji.png`, `emoji-cluster.png`, `repo-cluster.png`, `repo-highlight.png`), and `ADAPTER.txt` is unchanged (Vulkan, NVIDIA GeForce RTX 5090, driver `620.73.04`). The `metal-apple` baseline set is untouched and waits for re-adoption on Apple hardware (matching `out/UNIFIED-GLYPH-FIELD-BASELINE-2026-12-19.md`).

## Why the Baselines Moved

1. **Raised canonical default `z_wrap_spacing` from `0.15` to `0.5`** via a single shared constant `glyph_layout::repo::DEFAULT_Z_WRAP_SPACING = 0.5`, wired into `RepoParams::default()`, CLI `--z-wrap-spacing`, the windowed Debug panel label, the TUI launcher defaults, and `launch_config.example.toml`.
2. **Fixed Stage `+Repo` flat-Z long-line collision** in `crates/glyph-host/src/providers/repo_scene.rs`: removed the hardcoded `z_wrap_spacing: 0.0` override in `default_stage_repo_params()` so Stage `+Repo` inherits `RepoParams::default().z_wrap_spacing` (`0.5`), and deduplicated `build_repo_scene_and_renderer_from_prefetched()` through `stage_repo_scene_choice()` so it shares `wrap_mode`, `z_wrap_spacing`, `cluster_mode`, `tab_width`, and `layout_mode` with `default_stage_repo_params()`.

Across `native/fixtures/g-pick-repo/`, `wide.txt` is the only file containing lines longer than `wrap_cols` (100 columns): 8 of its 9 lines exceed 100 columns (up to 251,940 bytes, ~2,519 wrap segments), while `alpha.rs`, `empty.rs`, `long.md`, and `sub/deep.py` have 0 lines over 100 columns. Raising `z_wrap_spacing` from `0.15` to `0.5` increases `z_step` (`CELL_HEIGHT_WORLD * z_wrap_spacing`) from `0.15` to `0.5` world units per wrap segment (~3.33× deeper negative-Z recession), moving only the 3 golden views that display `wide.txt` under the default spacing.

## Counterfactual Proof

Rendering the exact 3 diverged golden commands with `--z-wrap-spacing 0.15` reproduced all 3 previous `out/tooling-ab/baseline/vulkan-nvidia/*.png` baselines **byte-equal**:
- `--load-repo fixtures/g-pick-repo --frames 2 --z-wrap-spacing 0.15` → byte-equal to prior `repo-wide.png`
- `--load-repo fixtures/g-pick-repo --frames 2 --wrap-mode down --z-wrap-spacing 0.15` → byte-equal to prior `repo-down.png`
- `--load-repo fixtures/g-pick-repo --frames 2 --cam-pose 30 -120 60 0 -12 --z-wrap-spacing 0.15` → byte-equal to prior `repo-back-oblique.png`

## Per-View Summary (`vulkan-nvidia` Before → After)

All 3 newly rendered PNGs were visually inspected before adoption:

| View | Mean Δ | Max Δ | Changed Pixels (> 0) | Pixels Δ > 16 | Visual Assessment |
|---|---:|---:|---:|---:|---|
| `repo-wide.png` | `0.6462` | `137` | `38,901` (`2.431%`) | `29,037` (`1.815%`) | `wide.txt` wrap-back ribbon recedes ~3.33× deeper behind `long.md`; clean depth occlusion, zero artifacts |
| `repo-down.png` | `5.6197` | `116` | `289,460` (`18.091%`) | `252,241` (`15.765%`) | Deeper `-0.5`/segment perspective taper across wrapped `wide.txt` pages; upper `z=0` shelf unchanged, zero artifacts |
| `repo-back-oblique.png` | `5.1080` | `137` | `247,565` (`15.473%`) | `198,030` (`12.377%`) | Deeper receding staircase with clearer near/mid-field line separation behind `long.md`; clean occlusion, zero Z-fighting |

The remaining 7 views (`demo.png`, `text.png`, `repo-zoom.png`, `emoji.png`, `emoji-cluster.png`, `repo-cluster.png`, `repo-highlight.png`) stayed byte-equal (`Mean Δ = 0.0000`, `Max Δ = 0`).

## Verification

Verified on this baseline adoption with:
- `./tools/gpu-run.sh cargo nextest run --workspace` (2,036 passed, 2 skipped; includes `glyph::private_names` 0 hits and Stage `+Repo` negative-Z wrapping unit test)
- `cargo test --workspace --doc` (1 passed)
- `cargo clippy --workspace --all-targets -- -D warnings` (0 warnings)
- `cargo fmt --all --check`
- `cargo glyph gate cargo-doc` (0 warnings)
- `cargo glyph gate cargo-check-no-ui` (0 warnings)
- `cargo glyph test corpus` (6/6 gates green)
- `./tools/gpu-run.sh cargo glyph test render` (`pick-oracle` 28/28 PASS, `hyper-oracle` 4/4 bit-exact PASS, `pixel-ab` 10/10 byte-equal on `vulkan-nvidia`)

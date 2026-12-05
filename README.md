# glyph3d-native

A renderer that lays source code out as text in 3D and draws it on the GPU:
a single file, an agent transcript, or an entire repository as a field of
files you fly through. Glyphs are drawn with Slug-style analytic coverage
(resolution-independent curves, no glyph textures), in pure Rust on wgpu.

What it is built for is SCALE with exactness. A repository of tens of
thousands of files and on the order of a hundred million glyphs loads in
seconds. Underneath, the layout engine is held bit-for-bit to an independent
reference, and every offscreen frame is byte-deterministic, so every change
is checked by execution rather than argument.

Platforms: macOS on Apple Silicon (Metal) and Linux x86_64 (Vulkan).

## Quickstart

Requirements: a recent Rust toolchain (MSRV 1.95); macOS/Apple Silicon or
Linux x86_64 with a Vulkan driver.

```sh
cargo glyph run                     # build if stale, then open the terminal wall
cargo glyph run --launcher          # the scene launcher instead
cargo glyph run --load-repo <dir>   # straight to a repo (any renderer flag works)
```

With no arguments the window is **the terminal wall**: an infinite flat
canvas of live terminals held by `g3d-termd` (its own repository; the wall
finds its `g3d-termd` beside itself, on `PATH` or in `~/.local/bin`). Pan, zoom,
type, split and group terminals, and open the fleet's agents from the
sidebar. `wallctl` drives a running wall from a shell (`wallctl wall.spawn`).
`tools/wall-install.sh` installs it where a person opens it from: an app
bundle on macOS, a desktop entry on Linux, and `g3d-wall` plus `wallctl` in
`~/.local/bin`. The wall's crates are `crates/wall-core` (the model and its
verbs), `crates/wall-control` (the control socket and `wallctl`),
`crates/term-session` (terminals and their screens) and
`crates/termd-client`; `docs/agents/layout.md` has the full account.

The launcher (`--launcher`) is a terminal menu: pick a scene (repo, file,
agent session, demo) and its options, press Enter, and the window opens;
close it and you are back in the menu. What you change there is saved to
your `launch_config.toml` (gitignored; `launch_config.example.toml`
documents every key), and repos you launch join its presets.

`cargo glyph` is a repo-scoped cargo alias (`.cargo/config.toml`) for the
project's build tool. Outside the repo, run the binary directly:
`<repo>/target/release/glyph3d-native --load-repo .`

### In a scene window

| Key | Does |
|---|---|
| WASD, E/R up, Q/F down, right-drag | fly; scroll changes speed |
| left click | pick a glyph |
| G | grab the picked file (mouse drags, scroll scales; G again releases) |
| C | grab the picked file's whole carrel (directory group); C again releases |
| h / t / x | highlight the line / tint the file / hide the file |
| B | toggle the ground environment |
| F1 | Debug panel: field mode, "Text detail" / "Show glyphs" LOD sliders, wrap spacing, "copy pose" |
| F2 | screenshot to `out/windowed-shot-*.png` (`GLYPH_POSE_PRINT=1` also prints its camera pose) |
| F7 | agent session browser |
| F8 | field HUD: mode, tiers, culling and GPU timings |

### What a repo load reads

The walker takes files whose extension is on a source list (about 60: Rust,
JS/TS, Python, Go, C/C++, Markdown, JSON, TOML, WGSL, shell, ...; see
`SOURCE_EXTENSIONS` in `native/src/repo/walk.rs`). It skips directories by
NAME (`.git`, `node_modules`, `target`, `build`, `dist`, `out`, `tmp`, and a
few more; `.gitignore` is not read), files over 10 MiB, and files that are
not UTF-8. So extensionless files (`Makefile`, `Dockerfile`) and unlisted
types (`.S`, `.proto`, `.ini`) are not shown. The load summary prints the
file count and the size and encoding skips.

## Field modes

How the glyphs live on the GPU, chosen with `--field-mode` (or the launcher,
or live from the Debug panel):

| Mode | Per glyph | What it means |
|---|---|---|
| `derived` (default) | 20 B record | compact; the vertex stage derives Y/Z from per-file tables |

No mode guesses colour at load: the lexical syntax colouring was retired on
2026-10-11, and colour arrives as byte spans from AST/LSP analysis
(`--highlight` takes a sidecar of such spans today). `--render-file` is a
one-item repo load. Every glyph stays individually editable (recolour,
background, transform), keyed by slot. Two other modes were deleted:
`instanced` (a 32 B record of every glyph's full placement) on 2026-10-31,
and `visible` (no slot per glyph: the GPU laid out only the lines on screen
each frame) on 2026-10-26; its design log is `out/history/VISIBLE-MODE.md`.

## Verification

```sh
cargo glyph test            # every gate; nonzero if anything is wrong
cargo glyph test rust       # iterate: rust | render | corpus
cargo glyph gates           # what each gate compares, and what it cannot see
```

The gates hold the production layout engine (HyperLayout) bit-for-bit to an
oracle-backed reference fold, ported from and checked against a recorded
corpus of the original JavaScript implementation; byte-compare golden
frames per GPU vendor (one set per rasterizer: `metal-apple`,
`vulkan-nvidia`); and refuse any compiler, clippy or rustdoc warning. Golden
images are never regenerated by the tool; re-baselining is a human decision.
`docs/agents/checks.md` is the full account, blind spots included.

## Where to read next

- `AGENTS.md`: what a builder needs first (worktrees, the checks to run, the
  rules), the repo map in short, and an index of `docs/agents/`: the full map,
  what every check does and cannot see, what is fenced, and the vocabulary.
- `native/AGENTS.md`: the renderer crate's rules and the wall's seams; its
  platform notes and every debug environment variable are in `docs/agents/`.
- `out/`: dated reports and design records (history, not current state).

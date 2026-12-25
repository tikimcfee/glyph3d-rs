# native: the layout seam

Moved out of `native/AGENTS.md` on 2026-12-05 (t37), unchanged.

## The layout seam

Everything that lays glyphs out goes through `crates/glyph-layout/src/layout.rs`
(the layout seam). Read that module header before adding a backend or a
caller; the short version:

- A backend takes `LayoutItem`s (bytes + `ItemParams` + `Paint` + group),
  appends instances to a caller-owned `GlyphArena`, and returns
  `ItemPlacement`s — a slot range, three counts, two extents. **No method on
  `LayoutGlyphs` returns a position.** That is the point: it is what lets a
  device-resident backend keep the glyphs on the device.
- A gate that needs the 32 B wire records asks `VerifyLayout`, a SEPARATE
  trait, so no method a caller holds RETURNS a position. That is what would let
  a device-resident backend keep glyphs on the device. **It does NOT mean the
  readback is gone** on the strategies that HAVE one — this file claimed
  otherwise until 2026-09-04 and was wrong, because `VerifyLayout` gates the
  API, not the copy. Do not widen `LayoutGlyphs` to return records.

  What DID delete the copy is the direct path: `HyperLayout::layout_items`
  writes instances straight into the caller's arena and materializes no 32 B
  wire record at all. The record path (`VerifyLayout`) remains as the
  verification form, and only `--hyper-oracle-check` takes it. Run
  `--repo-scan-only --repo-engine hyper|direct|batch|naive` for the per-stage
  split rather than trusting a figure here.
- `ItemParams::validate` runs in `LayoutGlyphs::layout_items`, a PROVIDED
  method. Implement `layout_validated_items`; a backend cannot forget the
  guard because it never calls it.
- Record compaction has one host reference, `layout::compact_records_into`
  (test-only today; the device Pass 2 emits compacted slots directly). It is
  the statement of what blanks, paint indexing and the extents mean, so a
  backend may differ about the FOLD — the thing the corpus checks — and is
  held to this for the rest.
- **Paint is indexed by RECORD, not by instance.** Compaction destroys the
  index that names a byte, so paint crosses the seam and is applied during
  compaction. Indexing it by instance is the tempting mistake and
  `layout::tests::paint_is_indexed_by_record_so_blanks_consume_an_entry`
  is what catches it.
- `layout::diff_backends` diffs two backends at the seam: placements and
  instances always, and records when BOTH have them. `--hyper-oracle-check`
  (gate `hyper-oracle`, `hyper_oracle.rs`) uses it to hold HyperLayout to the
  oracle-backed fold. (`--repo-verify`, which held HyperLayout to itself, was
  deleted on 2026-10-26: every `--repo-engine` is the same HyperLayout, and no
  mutation could make it fail.)
- **`HyperLayout` (`hyper`) is the DEFAULT layout engine** in pure Rust: a parallel,
  cache-blocked CPU layout engine using Rayon, intra-file line chunking, wrap-aware
  chunking for minified files, background pipelined prepasses, and aligned 8-burst /
  4-burst register slot emission. Emits compact 20-byte `DerivedSlot`s in
  `Derived` mode into HOST blocks that are the field's chunks (2026-10-26;
  `[glyph_scene] derived_block_slots`, `glyph_field::HostSlots`): the one host
  copy a makepad renderer publishes and the wgpu field uploads from, kept current
  by every slot write. (32-byte `RenderSlot`s for the Instanced mode went
  straight into mapped device memory or staged windows until that mode was
  retired, 2026-10-31.)
- **Paint is flat at load, colour arrives as spans** (2026-10-11). Every load
  paints `Paint::Flat`; per-glyph colour comes afterwards as byte spans (the
  `--highlight` sidecar and the seam's style runs: `style_file`). `Paint::PerRecord`
  and `Paint::ByteSpans` remain the layout's per-glyph forms. The lexical
  syntax heuristic — `Paint::SyntaxHeuristic`, `text::colorize_leaders`
  and the per-line device colouring with C17's whole-line colours at chunk
  cuts, `--color-mode` — was retired that day (decision: "it should be gone in
  general"); `--color-mode` is refused like any unknown flag, and a launch
  config's `color_mode = "flat"` still parses into nothing (`"syntax"` is
  refused, naming the retirement). The agent cards' comment-line guess in
  shown source went with it; their colours by event kind, result and diff
  line stay.
- `--repo-engine hyper|direct|batch|naive` selects the layout engine (the
  CubeCL compute engine, `cubecl`, was retired 2026-10-09):
  - `hyper` (default): parallel Rust CPU layout with sub-200ms visual init.
  - `direct` / `batch` / `naive`: the same `HyperLayout`, without `hyper`'s
    background prefetch; the stats line prints `batch`/`naive`'s
    readback/compaction phases.
- `--field-mode derived` selects the glyph field mode, of which one remains
  (`visible` was deleted on 2026-10-26, `out/history/VISIBLE-MODE.md`;
  `instanced` on 2026-10-31, and is refused):
  - `derived` (20 B per glyph; THE DEFAULT since 2026-10-11, Instanced
    retirement step 1 — no golden pixel moved): compact word layout, x stored,
    Y/Z derived in the vertex stage from the item table. Host-staged scenes
    (agent sessions; `--render-file` too until it became a one-item repo
    load, 2026-10-11) transcode their 48 B records against
    their own item table — the agent-session Carrel stages one item per text
    block (`agent_transcript::staging::block_item`) so derived y/z equal the
    absolute ones bit for bit. `nudge-glyph` y/z and `scale-glyph` have no
    lane here and reply "not representable" (x nudges apply).
  - (`instanced`, 32 B per glyph with precomputed 3D coordinates, held
    byte-equal to every golden by the `--field-mode instanced` equivalent
    from 2026-10-11, was retired on 2026-10-31: step 3 deleted its crate.)
  - **The Derived lanes are a load-time limit, per file** (`layout_hyper::derived_lane_overflow`,
    2026-10-10; per file since 2026-10-31): rows per item vs `ROW_MAX`, column pages
    vs `X_PAGE_MAX` (from Pass 1's `max_line_cols`), and items with a glyph past
    `ITEM_MAX`, checked once per load before any slot is emitted. Each item past a
    lane is laid out EMPTY with a warning naming it and its limit; every other item
    lands exactly where it would have (`an_item_past_a_lane_is_laid_out_empty_and_the_rest_is_untouched`).
    A limit costs its own file, never the load: torvalds/linux must always load
    (2026-10-31). Until that day the whole load fell back to Instanced. The
    emptied file keeps its bytes, so the pick cache refuses it (its bytes re-derive
    slots the layout never placed) rather than map a verb onto the next file's slots.
- **Tab stops are a recipe parameter** (`ItemParams::tab_width`, the
  type `fold::TabWidth`; 2026-10-11): a tab spans to the next multiple of N
  display cells of its logical line. A repo load takes `--tab-width`, else
  `[layout] tab_width_cells` (1, the layout before stops) through
  `RepoParams::tab_width`; `--hyper-oracle-check` applies the flag to its
  directory and text inputs (fixtures stay at one cell). Every HyperLayout
  walk asks `layout_hyper::tab_stop::TabStops` for a leader's measures: the
  line's cells come from the f64 line advance (exactly `cells x cell`), so a
  walk carries nothing new; a tab's ADVANCE lane is `f32(k) x cell` and the
  f64 line advance takes the exact `k x cell`. The one state a walk cannot
  rebuild is a chunk's start inside a long line: the per-chunk Pass 1 walk
  measures its tabs from the chunk's start, so `aggregate_chunk_prepasses`
  walks a newline-free chunk that holds a tab again from the true state
  (`walk_line_state`); `measure_continued_lines` takes the true seed
  already. `--render-file` is a one-item repo
  load (2026-10-11) with its own default, `[layout]
  render_file_tab_width_cells` (4, the stops its retired CPU stager had;
  `--tab-width` overrides it there too), resolved by
  `Cli::resolved_render_file_tab_width`. The agent-session cards stage
  through their own CPU code with fixed 4-cell stops and read no setting.
- A verify over ZERO items refuses. Before 2026-09-07 a missing corpus directory
  printed `PASS: 0 items, 0 instances` and exited 0 — the gate passing having
  compared nothing.

`fixtures/g-pick-repo/empty.rs` IS ZERO BYTES ON PURPOSE, and it is the only
input in the tree that reaches the page extent's origin seed. The seed binds
only for an item with ZERO records; before that file existed, seeding the
extent empty instead reddened its unit test and left all four screenshots
byte-equal, so pixel-ab could not see it at all. With the empty file in place
that same mutation moves `repo-wide.png` (verified 2026-09-04; `repo-zoom` is
framed on alpha.rs and still cannot see it, which is fine — one gate seeing it
is the point). Do not "tidy up" the empty file, and if the fixture is ever
rebuilt, put one back.


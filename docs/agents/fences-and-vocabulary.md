# Fences, and vocabulary

Moved out of root `AGENTS.md` on 2026-12-05 (t37), unchanged.

## Fences — generated, vendored, or immutable

| Path | Status | Why it is fenced |
|---|---|---|
| `assets/atlas/{curves,glyphmap,glyphs,codepoints}.bin` | generated | `tools/export-atlas.mjs` from `tools/vendor/ref` AND `emoji-sheet.bin` (the emoji slots after the web's 4,431); hand-edits are reverted by the next rebuild-and-compare |
| `assets/atlas/emoji-sheet.bin` | generated | `tools/gen_emoji_sheet.py` from the vendored Noto Color Emoji; regenerate it BEFORE the atlas bins, which read it |
| `assets/atlas/cluster-classes.bin` | generated | `tools/gen_cluster_table.py` from the vendored UCD — the class table every cluster-mode implementation reads; regenerate BEFORE the atlas bins, which carry it verbatim |
| `native/fixtures/emoji-corpus-{small,large}.txt` | generated | `tools/gen_emoji_corpus.py` from `codepoints.bin`'s v2 sequence section — the cluster demo corpus; a demo asset, not a golden input |
| `engine/glyph_schema.mjs` | generated | `tools/gen_schema.py` from `schema/glyph-identity.json`; the fixture generators read it, so editing the schema invalidates the corpus |
| `tools/vendor/` | vendored, hash-pinned | `vendor-manifest.py --check`; upstream drift is information, not failure |
| `schema/glyph-identity.json` | vendored verbatim | drift means an upstream refresh, not a local edit |
| `crates/*/shaders/*.wgsl` (the engine's in `crates/glyph-engine/shaders/` since 2026-12-05) | fenced | the glyph shader's Apple TBDR form is DERIVED from it by anchored substitution (`crates/glyph-field/src/footprint.rs`, C35): an edit to an anchor line panics at pipeline build on Metal and fails the Derived crate's wgsl tests everywhere. The naga tests (`crates/glyph-engine/tests/wgsl.rs`, and each field-mode crate's own `tests/wgsl.rs`) pin the shader *set* — that it compiles and exists, not what it draws. The only thing that sees a pixel change is the golden-view A/B, whose blind spots are in `checks.md`. That gap is why edits here need their own re-baselined change rather than an ordinary commit. (`glyph_field.wgsl`, the Instanced shader, went with that field on 2026-10-31; its emoji alpha contract moved into `glyph_field_derived.wgsl`'s header, a comment-only edit the goldens prove) |
| `native/fixtures/baseline-view.txt` | IMMUTABLE | it is the input to `text.png`; editing it re-baselines that check silently |
| `native/fixtures/emoji-view.txt` | IMMUTABLE | the input to `emoji.png`, one line per class of bitmap slot the trie carries; same reason |
| `native/fixtures/g-pick-repo/empty.rs` | IMMUTABLE, zero bytes | the only input that reaches the page-extent origin seed; deleting it removes a check's ability to see its subject without removing the check |
| `native/fixtures/chunk-cut.txt` | IMMUTABLE | hyper-oracle's only input built for the intra-line chunk-cut classes (C15): a sequence across each 64 KiB cut target, non-ASCII advances before each cut, a continuation wider than every ASCII row past the first page. Its cut positions are planned against the 64 KiB threshold and the cut rule, so changing either (or the file) can move a target off its sequence and silently weaken the gate — re-check by hand that each cut still lands where hyper-oracle needs it |
| `native/fixtures/highlight-alpha.tsv` | IMMUTABLE | the input to `repo-highlight.png`; DELIBERATELY out of byte order (the `1` span after the string span) — sorting it removes the frame's only witness for `sidecar-runs-unsorted` |
| `native/fixtures/chunk-cut-paint.txt` | IMMUTABLE | built as hyper-oracle's paint-tier input (C17; the tier was retired with the syntax heuristic on 2026-10-11, and the file's own header still says paint-tier): a `return` across every intra-line cut, one pure-ASCII cut line and one not. Still read as an intra-line-cut input by hyper-oracle's layout tiers, `windowed_emission_matches_unwindowed` (several chunks of one item: the witness `windowed-chunk-order-reversed` names); editing it moves its cuts and the gate's quoted volumes |
| `native/fixtures/tab-stops/` | IMMUTABLE | the tab-stop runs' corpus (hyper-oracle at `--tab-width` 4 and 8) and `tests/tab_stops.rs`'s frame (2026-10-11): tabs at a line's start, after non-ASCII and double-width glyphs, back to back, in wrapped rows and around a keycap (the strict run's ASCII-led head), and `long-line.txt`, a long tabbed line (built to put tabs on both sides of the deleted Visible field's segment seeds) |
| `native/fixtures/cubecl-fork/` | IMMUTABLE | named for the retired CubeCL fork check, now read by hyper-oracle (both runs) — the only committed input exercising paginate's m >= 3 / segment >= 3 classes, the cluster classes at wrap/page boundaries, and the empty-item placement class (`clusters.txt` + `empty.txt`). Editing it hollows hyper-oracle's coverage of those classes silently |
| `out/tooling-ab/baseline/<key>/` | tracked pixel oracle, one set per rasterizer; **golden** in build.toml | changes only on purpose, with a note saying why; the runner refuses to regenerate it. A new host adopts its own set by hand (the gate prints how); it never edits another's |

Hand-editing a generated file buys a failure on the next run. Regenerate instead
(`python3 tools/gen_schema.py`,
`node tools/export-atlas.mjs`; `pixi run gen-schema` is the first).

**Which language a thing is written in is a correctness decision, not taste.**
Code that produces or checks an ANSWER stays in its own language, deliberately:
`tools/g_pick_oracle.py` computes a fold independently and adjudicates the Rust
against it, and the vendored JS produces the corpus's expected values. Port
either to Rust and it becomes a second Rust implementation that can share a
fault with the thing it validates — the check would stay green and stop meaning
anything. Machinery that merely RUNS things has no such claim on its language:
the mutation harness edits a file, runs a check and matches a string, so it
moved from Python into `glyph` without argument. Ask which one you are holding
before you rewrite it.

**The JS repo this engine was ported from (glyph3d-js) is read-only history.** It is
the JS oracle this engine was ported from, now retired: `tools/vendor/ref` and
`engine/fixtures/inputs/` are revision-pinned snapshots of it, and the two have
deliberately forked. Edits there are invisible to every check here, so they
cannot be verified and cannot be trusted.

Dependency pins (wgpu 30, winit 0.30, glam 0.33, egui 0.36):
no bump without its own pass. The past bumps were done as multi-part
work and their reports (`out/history/STAGE_H_REPORT.md`, `STAGE_I_REPORT.md`) are worth
reading — but they agree on less than they look like they do, each having
reinvented its own structure, so take the invariant and not the format: **one
dependency per commit, the full battery green before each commit lands** (not
after, in bulk), the resolved version checked against the published manifest
rather than against a plan, a call-site sweep, and the golden views `cmp`'d into a
named scratch dir. Record what moved and why.

## Vocabulary — and which numbers are alive

Three numbering schemes exist in this tree and two of them are dead. This is the
single most common way to misread the repo, so:

- **Lettered stages (A–L)** are **history, not structure.** `out/history/STAGE_*_REPORT.md`
  are records of landed work and keep their names on purpose. There has never
  been a canonical index, and there cannot be one now: some letters have no
  report and survive only as retrospective mentions inside later ones. The
  convention is **retired** — see "Where work lands". Outside `out/`, a stage
  letter is archaeology. When you touch a comment carrying one, prefer the
  substance ("since the layout seam", "since the carrier split") over the letter.
- **`Stage 0`–`4` is ambiguous and binds to two different lists.** The live one is
  the reference port: 0 = fixture parity, 1 = trie, 2 = fold, 3 = scan,
  4 = bake (3 and 4 deleted 2026-10-26) — the `--fixture-*` instruments carry
  those names, and the
  `port: stage N` commits record them. The dead one numbered the layout-seam
  work. Some source comments still reference the dead scheme unqualified.
  Name the thing, not the number.
- **Check numbers (0–9, 1b, 8b)** were positions in one shell script and were
  renumbered twice before the gates got names (2026-09-06). The live
  identifiers are the `[[gate]] name =` strings in `build.toml`
  (manifest … pixel-ab); `cargo glyph gates` lists them. Old reports and
  comments still use the numbers — map by name.


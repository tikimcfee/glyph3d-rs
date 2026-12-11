# What the checks actually do

Moved out of root `AGENTS.md` on 2026-12-05 (t37), unchanged, with § Retired, § What the whole battery cannot see and § Earning a green. "Below" and "above" mean in this file; § The tool is `build-and-tools.md`, § Fences is `fences-and-vocabulary.md`.

Fifteen gates (2026-10-26; `cargo glyph gates` is the live list), in `build.toml` order. For each: what it compares, what makes it
red, and **what it cannot see**. The last is the part worth reading. A check is
a claim about a counterfactual, and a check whose blind spot you don't know is
a green you can't price. (Gates were once numbered positions in one shell
script, `N/9`, renumbered twice; old reports use the numbers — map by name.)

**The mutation names below are history** (mutation testing was retired on
2026-11-24, § The tool). Where a gate says "`atlas-pin-moved` proves it", the
name is a defect class that gate was once shown to catch, by a mutation that
reddened it; its declaration, with its `why`, is in `build.toml` before that
date. Nothing re-proves it today.

**Products — `glyph build`, and the first thing `test` does.** Not a check, and
it cannot catch anything; it is here because everything below is a statement
about an artifact, and a stale one makes every statement false. The renderer
is a *product*: nothing to compare against, it only has to be CURRENT.
Currency is a content hash of the declared inputs — `native/src`, `crates/`,
`native/Cargo.toml`, `glyph/Cargo.toml`, and the root `Cargo.toml`,
`Cargo.lock` and `.cargo/config.toml` — stamped at build time, rebuilt only
when that hash moved. Its build makes the test binaries too
(`cargo build --release --lib --bins --tests`, 2026-10-26): one cargo
compiles the renderer crate and its `cfg(test)` twin side by side, and
cargo-test finds them built. It is built at WORKSPACE scope, the scope cargo-build
and cargo-test rebuild it at: a package-scope build resolves features for the
renderer alone and links different bytes, so until 2026-10-09 the stamp
vouched for one binary and every gate after cargo-build ran another (which
is also why `glyph/Cargo.toml`, whose dependencies' features reach the
renderer, is an input). Red only on a compile error, which is FATAL (the battery stops): a
stale binary makes every gate below a statement about the wrong build. Blind
to an input the list does not name: until 2026-10-09 it named a lockfile that
no longer existed and omitted the real one, so a dependency bump left the
renderer "current" (measured). `manifest` now refuses an input that matches no
file. Nor is the tree all cargo builds from: since 2026-11-01 the stamp also
hashes the build environment (`glyph/src/build_env.rs`): every cargo config
file cargo reads for the checkout (`.cargo/config.toml` in it and its
ancestors, `$CARGO_HOME`'s, and what each `include`s, the host's build profile
among them), the `CARGO_PROFILE_*`, `CARGO_TARGET_*`, `CARGO_BUILD_*`,
`RUSTFLAGS` and `RUSTC*` variables, and `rustc -vV`. A profile, flag or
toolchain changed outside the tree stales the renderer like an edit, and the
products step prints what moved. Blind to a `--config` argument (no product
build passes one). `stamp-blind-to-build-env` and
`build-env-includes-unfollowed` prove it.
The stamp judges by content and cargo by mtime, so the two can disagree: an
input put back with an OLDER mtime than the last build (`rsync -a`, `cp -p`,
`tar x`, some checkouts and stashes) made the stamp say "rebuild" and cargo
say "fresh", and the stamp then vouched for a binary built from the other
content (2026-11-01, workstation: a test binary kept a branch's scratch
tests). Since then the stamp keeps each input's hash beside it
(`target/.glyph-stamps/<product>.inputs`), and before a build every input
whose content differs from that record, or that it does not name (all of
them, the first time), has its mtime moved to now, so cargo rebuilds what
reads it and no more. Blind to a product rebuilt by a cargo
outside the runner (a hand `cargo build` of other content, then the content
put back old): the record says what the runner last built, not what is on
disk. `stale-input-untouched` proves it.

**manifest.** `build.toml` against itself: every `needs` resolves and orders,
every gate names a real target, every golden output is keyed by
`{gpu}`, and every product input — glob or literal — matches at least one
file. Blind to whether the declared inputs are the RIGHT ones: it proves a
pattern matches something, never that it matches everything that matters.

**committed-artifacts.** One mechanism per generator, all driven from
build.toml: generator-native check modes for the schema (`gen_schema.py
--check`, which also runs the schema's own invariant validation), the emoji
sheet (`gen_emoji_sheet.py --check`), the cluster class table
(`gen_cluster_table.py --check`) and the emoji demo corpus
(`gen_emoji_corpus.py --check`); the four atlas bins are rebuilt by
`export-atlas.mjs` into a scratch dir and `cmp`'d. (The schema was ungated from the engine's retirement
until 2026-10-09: its generator still emitted a half for the retired engine,
so `--check` was red and no artifact declared it.) Red when a generated
artifact is hand-edited, or a generator changes behaviour. Blind to
whether the *inputs* are right: it proves each artifact is what its generator
makes, not that what it makes is correct. For the atlas's lookup tables,
atlas-tables (next) checks part of that.

**atlas-tables** (`tools/check_atlas.py`, 2026-10-09). What `codepoints.bin`
and `glyphs.bin` MEAN, where it can be checked: the two agree (magic, version,
shape, upem, missing-block metrics, the sequence slots ending at glyphs.bin's
slot count), pinned lookups resolve where they must ('A' 34, ' ' 1, RAT 3839,
ROCKET 4759, TAG SPACE missing, the ZWJ family 6819), every entry is one em
tall and block 0 is the missing block. These checks lived in the generator of
`engine-trie.bin`, a re-containering of the same tables for the retired engine
that no Rust code read; the blob was retired (D9) and its checks kept. Its
domain sweep — the font-unit → world conversion is the NEAREST f32 to the
exact quotient, ties to even, over every u16 — now runs in Rust against the
conversion that ships (`text::tests::fu_to_world_is_the_nearest_f32`).
`atlas-pin-moved` proves this gate, `fu-to-world-wrong-denominator` the
sweep. Blind to every codepoint and sequence outside the pins.

The same gate rebuilds the **fixture corpus** in a **scratch copy** of
`engine/fixtures` (generators + vendored inputs + the `../glyph_schema.mjs`
edge) and byte-compares against the committed 26 — an older form deleted the
committed fixtures in place and restored them with `git checkout`, which
needed the restore to be exactly right. The expected count (26 pipe)
is **declared in build.toml**, never derived from the tree under test: the
old gate `ls`-counted the tree it was checking, so a deleted fixture lowered
both sides of the comparison and stayed green (measured 2026-09-06: eleven of
twelve gates green on a shrunken corpus; only the fixture.rs pin caught it).
The Rust-side pins stay — declared count in build.toml and hard pin in the
test suite are two independent witnesses, not duplicate coverage. Blind to
whether the oracle is *correct* — it proves reproducibility, not truth. And
it only proves the corpus is what it was: whether the Rust layout still
AGREES with the corpus is the job of the reference-port gate (below).

**atlas-verify** (`tools/verify_atlas.py`, gated 2026-10-11). The other half
of what the atlas MEANS: the curve texture (header, width, two texels per
curve, payload sized to the curve count, coordinates that fit u16, zero row
padding), the glyph-map texture (every outline range inside the curve count,
`curveStart` monotonic, bitmap entries of the one shape), `glyphs.bin` against
the glyph map texel for texel, `codepoints.bin`'s section layout (the sequence
section ending exactly where the class section starts, and that section equal
to `cluster-classes.bin` byte for byte), the sequence rows, a handful of
lookups, and every bitmap slot's cell inside the emoji sheet. The script had
asserted all of this since the export was written and was run by nothing: the
previous version of this file listed it under "What the whole battery cannot
see". `atlas-glyphmap-disagreement` proves it. Blind to what a curve DRAWS
(the texture is checked for shape and range, never rendered: only pixel-ab
sees a glyph), to which curves the glyph map assigns to which glyph, and, like
atlas-tables, to every codepoint outside its lookups.

**vendor-hashes.** The hashes of the vendored + derived files
(`vendor-manifest.py --check`; the two `hb.*` files are additionally re-derived
from their ref sources and byte-compared — a semantic pin, not just a hash;
third-party files are also held to their recorded fetch hash). Blind to
upstream drift **by design** (a difference there is information, not a
failure), and blind to a vendored file that matches its own recorded hash while
being the wrong revision for the fixtures that depend on it — which has
happened here, and is caught today only by the fixture rebuild above.

**cargo-build.** `cargo build --release`, zero warnings. Red on any
warning rustc emits; a build ERROR is fatal (the battery stops). Blind to
anything silenced with `#[expect(..., reason)]` (an expectation that stops
being met is itself a warning, so a silence cannot outlive its cause).

**cargo-check-no-ui** (2026-10-09). `cargo check` of the renderer with
`--no-default-features`, all targets, zero warnings, twice, in its own
`target/no-ui` so the changed feature sets never invalidate the main build:
with `--features windowed` (the window without the egui overlay) and bare
(since 2026-10-26: the engine with no window, what a host that owns its
window and event loop links; since 2026-10-31 with no wgpu either, the
`wgpu` feature off: the scene, layout, picks, verbs and frames, drawn by
the host's own renderer). The bare build's `cargo tree` must hold the
renderer and no `winit`, `egui` or `wgpu` crate. It exists because these
builds are supported and nothing compiled the first: an `egui` use outside
the `egui-ui` gate broke it unnoticed (C24, found by the GPU research agent).
`egui-use-ungated` proves the windowed half, `windowed-module-ungated` and
`renderer-module-ungated` the bare compile, `winit-unconditional` and
`wgpu-unconditional` the tree. Blind to whether either build RUNS correctly
— they are checked, not executed — and to a windowing or GPU crate in the
bare tree whose name starts with none of the three.

**cargo-clippy.** `cargo clippy --release`, zero warnings. Same, for lints.
It runs with `--all-targets` (since 2026-10-09), so test code is linted too:
until then 14 test-only lints had piled up unseen, one of them deny-level.
Lint levels live in the root `Cargo.toml`'s `[workspace.lints]` (2026-10-11),
one lint per commit with all of its fixes. Blind to anything silenced with
`#[expect(..., reason)]`; a bare `#[allow]` is itself a warning.

**cargo-fmt.** `cargo fmt --all --check`, no diffs (2026-12-04). `rustfmt.toml` pins
`edition` and `style_edition` 2021, so the Mac and Linux format alike. The one
formatting-only commit is listed in `.git-blame-ignore-revs`
(`git config blame.ignoreRevsFile .git-blame-ignore-revs`). Run `cargo fmt --all` before
committing. Blind to the excluded workspace (`experiments/`).

**cargo-doc.** `cargo doc --workspace --release --no-deps`, zero warnings (every
workspace crate since 2026-10-11; before that the renderer alone, so a dead
link in `crates/` or `glyph/` was read by nothing: a planted one measured
0 warnings under the old command and 2 under the new one). Red when a doc comment names
a symbol that no longer exists, or leaves an HTML tag open. It exists because
renames are constant here and this was the one class the battery could not see:
two links to `Engine::records` survived its rename to `read_back` through a full
green run. Blind to whether the prose is TRUE — it checks that the symbols named
still exist, not that the sentence around them is current.

**What proves cargo-build, cargo-clippy and cargo-doc** (2026-10-26). Their
value is the runner counting each tool's warnings and running rustdoc over
the workspace, so the runner's own unit tests hold that
(`warn_count_counts_each_tools_warnings_once`,
`the_doc_gate_documents_the_workspace`, f99d8e0), which still run in
cargo-test.

**orphans** (2026-10-11; read off rustc since 2026-10-26). A `.rs` file
that no `mod` declaration reaches is not compiled at all, and rustc says
nothing about it. The gate lists every `.rs` file under each workspace
package's `src/` that no unit of the test build read, by rustc's own
dep-info (`glyph/src/test_build.rs`): every unit `cargo test --release
--no-run` builds — each lib, its `cfg(test)` harness, the bins and theirs,
the integration tests — which is the build cargo-test runs, so the gate
costs a parse. The realistic loss is a dropped `#[cfg(test)] mod tests;`:
the file's tests stop existing, and until this gate only the cargo-test
floor might have noticed, by count. `tests-mod-dropped` proves it. Until
2026-10-26 it was `tools/check-orphans.sh` over cargo-modules, which loaded
the workspace again for each of its 9 targets (24 s after an edit, 48 s
with nothing changed, measured under load) and could not check the
renderer's bin (its modules live in the lib). Blind to a file reached only
under a cfg the host does not set (target_os branches; non-default
features, of which there are none today).

**cargo-test.** Every test binary in the workspace: naga WGSL validation (the
renderer's and each field-mode crate's), CLI parity, encase lane layout,
`ItemParams` validation, the layout-seam suites, the fixture loader and its
refusals, the fold unit suites (wrap, paginate and tab-stop
rules), `text::reference_layout` bit-exact against every in-domain fixture's
recorded answers, the agent event reader against rmuxai's vendored
conformance corpus (`tools/vendor/rmuxai/`), the launcher, and the runner's own
verdict logic. The count is deliberately not written here — `cargo glyph test`
prints it next to the floor on every run, and a number in this paragraph would
be one more thing to forget. Red when a test fails, when a whole test binary
stops reporting, or when **fewer than `test_floor` tests actually run** — the
floor lives in `build.toml [settings]`. That floor is a ratchet, not an
equality: adding tests never reddens it, and when the real count rises above
it every green run prints a NOTE saying how far above it the count is — so it
cannot decay into a figure far below reality without saying so. The floor is
main's: a branch carries it from its last merge of main, is judged by it, and
never edits it (when every branch raised it, any two landings conflicted on
that one line, friction #149, 2026-12-09). The landing lead raises it once per
landed batch, on main: `cargo glyph floor --raise` runs this gate and writes
its count, never lower than the floor already there. A branch lowers it only
on purpose, saying so in its commit. The runner runs the binaries itself, not `cargo test` (2026-10-26): the
ones `cargo test --release --no-run` names, each from its package's
directory with `CARGO_MANIFEST_DIR` set as cargo sets it, plus `cargo test
--doc`, all at once (cargo ran them one after another: 29 s serially, 22 s
at once, measured under load). A failing binary no longer stops the ones
after it, and a binary that reports no result is red by name. The long
pole was one test, `hyper_oracle::tests::tab_stops_agree_on_every_tier`:
a grid of 24 cases run one after another, 11 s; run at once, 2.7 s.
Each binary is bounded by `process_timeout_secs` (above, 2026-11-01), and
every green run prints its slowest binary against that limit.

The floor exists because the previous form could not fail. It counted
`test result: ok` summary lines and required two; at the time there were
exactly two binaries, so the threshold was met by the tree's SHAPE rather than
by anything running. Verified 2026-09-06: marking three tests `#[ignore]` left
the old check printing `PASS tests green` and the new one printing
`FAIL — 82 tests ran, floor is 85`. The realistic loss was never deletion — it
is a dropped `mod` declaration or an `#[ignore]` that outlives its reason,
neither of which rustc says a word about. **This matters more than it looks**,
because the pin that keeps the fixture corpus from silently shrinking
(`native/src/fixture.rs`, 26 pipe, worded "update deliberately") lives inside
this check.

**pick-oracle** (`tools/check-pick-oracle.sh`). Scripted picks and pixel-ray
round trips from the native binary against an independent Python fold oracle.
Red on any pick resolving to the wrong record. Since 2026-09-10 it also probes
`native/fixtures/emoji-view.txt`: a row/col pick never sees a glyph's advance
(col is a leader count on both sides), so the emoji probes are pixel-ray
round trips on a double-advance cell and on the cell two leaders AFTER it —
the place a mis-sized rect would put the ray in the wrong glyph. The oracle
itself knows nothing of advances, which is why it is a witness here. One
mechanical caution: under `set -euo pipefail` an oracle that exits nonzero
inside a command substitution aborts the script mid-run. The wrapper still
reports FAIL, but every check after the abort point silently did not run.
Blind to pick paths outside the scripted set.

**reference-port** (`tools/check-fixture-parity.sh`; re-gated 2026-10-09).
The Rust layout forms against the JS oracle's recorded answers, three halves,
with the volumes they clear — quote these when you change it, because a count
that quietly drops is how this check would go vacuous without going red:
`--fixture-trie` (26 fixtures, 23,552 trie entries rebuilt from bytes),
`--fixture-fold` (the serial fold, 155,222 leaders, 1,874,328 per-byte lanes
bit-exact) and `--fixture-reference` (text.rs over its domain: 4 fixtures,
5,332 records). The script declares the corpus size (26) and refuses any
other; the reference fails if nothing was in domain. Red on any lane that
differs. (The scan form and the bake, `scan.rs`/`bake.rs`, held here until
2026-10-26, were deleted: nothing shipped them; the scan was the retired GPU
compute layout's dispatch structure.) `phantom-row` and `advance-zeroed` prove it reddens
through the fold, `fixture-deleted` that a shrunken corpus is refused. Blind
to the engines that SHIP — these are `fold.rs`/`text.rs` and the trie,
not HyperLayout — to the atlas trie (each fixture carries its own
synthetic one), and silently to the 22 fixtures outside text.rs's domain. The
parse is checked only through the lanes computed from it: the second loader
it was once diffed against (Mojo) is retired.

**hyper-oracle** (`--hyper-oracle-check`, `native/src/hyper_oracle.rs`; new
2026-10-09; **green** since the C10/C13 fix the same day, and over the paged
fixtures too since the C14 fix, dd6fe01). HyperLayout —
the production layout engine — against an oracle-backed reference:
`fold::run_pipeline` (decode, sequence pass, fold, paginate — the form
reference-port holds bit-exact to the oracle), its records compacted by
`layout::compact_records_into` and diffed through `layout::diff_backends`
plus a per-record tally that names the byte and both glyph ids. Four tiers:
records (HyperLayout's recording path), host instances and placements (its
host Pass 2, what a device-less load runs), and the DEVICE Pass 2
(`pass2_device.rs`, what every GPU load runs) in the Derived slot format
plus its placements (in both formats until the Instanced field's RenderSlot
went, 2026-10-31). The device tier runs the production emitter into host
memory: every destination hands the same `EmitInputs::run` a raw address of
writable memory, so only where the bytes land is swapped. Corpus: the 26 pipe fixtures' bytes and item params (each item
its own buffer, as a repo file is, in its own cluster mode; `paged-rows`,
`paged-cols` and `scroll-only` carry the `page_rows`/`page_cols`/`scroll_rows`
classes), the IMMUTABLE
`cubecl-fork` corpus, `g-cluster-repo`, `overflow-leads.txt` (the
out-of-range decode input no check read after 2026-09-30), `g-pick-repo`
(every repo golden's corpus; `wide.txt` is cut inside its long line) and the
IMMUTABLE `chunk-cut.txt` and `chunk-cut-paint.txt` (built for the
intra-line cut classes, below) in cluster mode, then those six again in leader
mode. STRICT refuses zero records, zero
resolved sequences, and zero ASCII-led sequences; both runs refuse zero device
slots. **History**: red on arrival, 6 of 29 corpora. The keycap class
(HyperLayout's ASCII fast path never asked whether `1` starts a sequence, so
`1️⃣` laid out as `1` plus a stray mark) and the cluster MODE (ignored:
leader-mode ZWJ zeroed in `cluster-zwj`; 29,826 records of `cubecl-fork` +
`g-cluster-repo` under `--cluster-mode leader`) were fixed together; the
device tier, added with the fix, then found the device Pass 2's page extent
dropping the newline's own record (fixed too; page extents feed no pixel).
The three paged fixtures were split out to a red `hyper-oracle-paged` gate
until C14 was fixed (both Pass 2 paths paginated them unlike the fold:
`row + scroll_rows`, `y_page` from the unscrolled row, `x_page` dropped
without `page_rows`; the device line path never turned a column page; Pass 1's
stride took an unterminated line's x after its last advance). Records agreed
throughout — the recording path had its own, correct paginate. The emitters
now share one transcription of `fold::paginate`, `layout_hyper/page.rs`.
Note that every REPO load is paged (`file_item_params` sets `has_page` and
`page_rows`; only `scroll_rows` and `page_cols` are unset), so this code is
on the common path. What the two sides SHARE, and this therefore cannot see: the atlas trie
(`TrieTable::lookup`, `fu_to_world` — the fixtures' own tries are world-unit
and HyperLayout resolves font units, so the oracle has never seen the atlas
trie), and `fold::{rows_for_line, wrap_segment_of, wrap_row_of}`, which
HyperLayout borrows from the reference (reference-port fences those:
`phantom-row` reddens it and leaves this gate's count unmoved). Also blind to
the device path past the emitter (the staging copy, buffer chunking), the
Derived field's vertex-stage Y/Z, and the Pass 1 prefetch. Two paging
classes no gate corpus reaches — a column page that turns inside a fold unit
(`page_cols` under a different `wrap_width`) and an unterminated widest last
line in a multi-page item — are fenced by the unit grid
`hyper_oracle::tests::pagination_agrees_on_every_tier` instead (cargo-test).
Mutations: `hyper-head-advance`, `hyper-keycap-lookahead-dropped`,
`hyper-leader-mode-ignored`, `hyper-page-scroll-sign`, and three only the
device tier can see, `hyper-device-leader-mode-ignored`,
`hyper-device-newline-page` and `hyper-device-x-page-dropped`; on cargo-test,
`hyper-device-page-cols-run` and `hyper-pass1-stride-after-advance` (the two
classes above).
**Intra-line chunk cuts (C15, fixed 2026-10-09).** A line with no newline
within 64 KiB of the chunk threshold is cut INSIDE the line, and the chunk
after the cut inherits the line's column and advances. Two defects lived
there, both found and re-derived on this gate's device tier: the inherited
segment advance was a product (`(col % fold_unit) * ascii_adv`), not the
fold's running f32 sum (65 slots of `g-pick-repo/wide.txt` an ulp off), and
the cut fell on any codepoint boundary, so a sequence across it was resolved
in two halves by the chunked passes (the device emitted the pieces; Pass 1's
survivor count outran the host emission). Now a cut lands only before an
ASCII byte (the atlas asserts no sequence has an ASCII member after its
first), the seed is the running sum, and Pass 1 measures a continued line's
width with its true seed wherever the page stride reaches an output.
`chunk-cut.txt` carries a sequence across each of its three 64 KiB targets,
non-ASCII advances before each cut, and continuations wider than any ASCII
segment past the first page; mutations `hyper-chunk-seed-product`,
`hyper-chunk-cut-splits-sequences` and `hyper-continued-line-unmeasured`.
**The paint tier** (C17, 2026-10-09; RETIRED 2026-10-11 with the syntax
heuristic). A fifth tier held the device Pass 2's line-by-line syntax
colouring to the whole-item colouriser. Red on arrival, it found four
disagreements, each fixed then, one of which moved pixels (the device
restarted its colouring at every intra-line cut: 578 of `wide.txt`'s
glyphs). When every load began painting flat there was nothing left for it
to compare, and it went with its five mutations (`hyper-cut-head-own-share`,
`hyper-cut-tail-own-share`, `hyper-comment-line-indent-painted`,
`colorizer-fills-any-word-colour`, `colorizer-last-word-unflushed`). Its
input, `chunk-cut-paint.txt`, stays: the layout tiers and the windowed-emission
test read it as an intra-line-cut input.
Per-glyph colour through the device Pass 2 is seen by cargo-test alone:
`hyper_byte_spans_painting` and `resolve_spans_and_inplace_update_slot_colors`
(byte spans), `windowed_emission_matches_unwindowed` (per-record paint
through the windows). (A visible tier's span half saw it too, from
2026-10-10 until the Visible field was deleted on 2026-10-26; that tier was
the gate's only GPU use, so every tier now runs on the CPU.)
Measured but ungated (2026-10-09): a 94 MB tree of crates.io sources
is bit-exact on every tier in both modes (99 M records).
**Tab stops** (2026-10-11, `fold::TabWidth`; `[layout] tab_width_cells` /
`--tab-width`, default 1). A tab advances to the next multiple of N display
cells counted from the start of its LOGICAL line (a double-width glyph counts
two; a wrap segment or column page does not restart the count); one cell is
the layout before tab stops, and every golden and fixture is taken at one.
Every engine recovers the line's cells from what it already carries — the
f64 line advance is exactly `cells x cell` — and a chunk inside a long line that holds a tab is walked again from the
true line state by the aggregation (the per-chunk walk measured it from its
own start). Two more runs of this gate hold every tier to the serial fold at
`--tab-width 4` (strict: `tab-stops`, `g-cluster-repo`, `g-pick-repo`;
413,131 records, 658 tabs wider than a cell) and `--tab-width 8` (leader:
`tab-stops`; 5,311 records, 695 tabs, stops of 5 and 7 cells whose `f32(k) x
cell` rounds); each refuses a corpus in which no tab spanned more than one
cell. **No oracle has tab stops**: past one cell the reference is fold.rs's
own rule, held by `fold::tests` to `text::reference_layout` (the independent
lineage, which computes the stop itself) and to the oracle-backed one-cell
fold over the spaces a tab stands for. A TABBED line long enough to be cut
into chunks reaches no gate corpus; `hyper_oracle::tests::tab_stops_agree_on_every_tier`
(cargo-test) carries a 135 KB one, asserted to cut where its line is off a
stop. **An item past a Derived lane** (2026-11-27). The device tier applies the
load's own rule before it emits (`layout_hyper::derived_lane_overflow`, the
same code): an item past a lane is laid out EMPTY, and the tier holds the
emitter to exactly that (no slot, the empty item's placement, the items after
it where the stream then has them), counted apart (`device_lane_items`). Until
then it emitted every item as given, which no load does. In release
`glyph_field_derived::pack_row` clamps a lane it cannot hold, and the
reference slot was built through the same `pack_row`, so the two agreed on
the clamp: the tab-stop grid's column-paged shape (six cells a page over a
135 KB line: tens of thousands of column pages against a lane of 255) passed
having compared nothing true about that lane, and in a debug build the
assertion in `pack_row` failed the test instead. Neither the paging nor the
assertion was wrong. No gate corpus holds such an item (the gate's volumes
did not move), and the grid has a second column-paged shape, 2,048 cells a
page, where the long line turns its pages inside the lane across its chunk
cuts. `hyper_oracle::tests::the_device_tier_holds_an_item_past_a_lane_to_laid_out_empty`
is the small form.
Mutations: `hyper-device-tab-stop-ignored` here;
`hyper-tab-chunk-rewalk-skipped`, `fold-tab-line-advance-rounded` and
`tab-cells-always-a-whole-stop` on cargo-test. `native/tests/tab_stops.rs`
renders the `tab-stops` frame at widths 1, 4 and 8 in every field (Derived
and Instanced, held to the same frame, until 2026-10-31). `--render-file` is a one-item
repo load since 2026-10-11 and lays its tabs out by this same rule, at its
own default `[layout] render_file_tab_width_cells = 4` (the stops its
retired CPU stager had; `text.png` has tabs), `--tab-width` overriding it.
The agent-session cards stage through their own CPU code, which keeps fixed
4-cell stops and reads no setting.

**pixel-ab.** The golden views re-rendered and byte-compared against
`out/tooling-ab/baseline/<key>/` — `cargo glyph graph` lists them, and the count
is deliberately not repeated here because it has changed. This is the **only**
check that sees pixels. In build.toml those PNGs are class **golden**: verified,
with NO build path — the runner refuses to regenerate them, because re-baselining
is a human act. Red on any change to camera, shading, layout, shaping or culling
that reaches one of those frames. Blind to everything outside them, and it cannot
distinguish a regression from an intentional change, which is deliberate. A
commit that moves a pixel on purpose re-baselines in the same commit and says
why; one that does not leaves every later change unprovable on that platform
(2026-10-07/08: a camera recentre and a palette change landed without
re-baselining, and both platforms' sets went red until 2026-10-09, when both
were re-adopted — `21f9aef` names the commit behind every pixel that had
moved, and the walk found two regressions the red gate had hidden: a perf
commit that culled `long.md`'s far lines (`048d403`, repaired by `9c96ad1`)
and per-chunk syntax colouring (`8b28f1f`, C17). A red gate stops seeing the
NEXT change too).

**Re-adopted on vulkan-nvidia 2026-10-11 (step 2 and C33), and on
metal-apple 2026-10-24 (the same two, with C35); vulkan-nvidia again
2026-12-03 for the NVIDIA 620.73.04 driver, no pixel from code** (23 px
across eight frames, lone edge pixels a level or two off, every one the
driver's: the Oct 11 tree renders them on the new driver, and its commit
says how that was shown). Pixel-ab had been red on vulkan-nvidia from the
driver update until then, so no change in that stretch was pixel-checked
there. For the Oct 11 adoption: two changes moved frames, and one adoption took both. The syntax
heuristic's retirement (C33) took the token colour out of eight frames, each
new frame byte-equal to the old code's flat render, so nothing but colour
moved (the table is § 10 of
`out/DESIGN-VIEWS-SLABS-POSES-2026-10-11.md`). Step 2 — `--render-file`
became a one-item repo load — moved `text`, `emoji` and `emoji-cluster`
beyond colour, attributed as follows. Every moved pixel is
attributed, each cause measured by toggling it, in
`out/DESIGN-VIEWS-SLABS-POSES-2026-10-11.md` § 9 (re-measured 2026-10-11
after `--render-file` took 4-cell tab stops, `[layout]
render_file_tab_width_cells`): `text` 200 px of edge flips (max delta 4;
it was 71,020 at one-cell tabs), the fold's f32 running-sum x and the camera
fit an ulp wider from it acting together, neither moving a pixel alone;
`emoji` 3,372 px of edge flips from the same two causes; `emoji-cluster`
2,217 px (1,121 the shared colouriser's `#` comment painting `bare:` after a
keycap, the rest the same summation). No tab-stop pixel remains. The camera fit stays measured by ink, not rounded to whole
cells: the ink is the width (confirmed at adoption). All nine pixel-ab mutations
were re-proven against the new frames. **metal-apple was re-adopted on
2026-10-24**, once C35 (below) had made its oblique frame byte-stable: one
adoption took step 2, C33 and C35 together, and its commit carries the
attribution. Until then the gate was red there on those eight frames, and
every pixel-ab mutation's gate read ALREADY RED.

**One golden set per rasterizer, since 2026-09-07.** `<key>` is what the
renderer prints from `--gpu-key`: `<backend>-<vendor>` off the adapter wgpu
actually picked (`metal-apple`, `vulkan-nvidia`), resolved by the runner from
the `{gpu}` token in build.toml. The first Linux run showed why: against the
Metal set, NVIDIA's Vulkan rasterizer differs by ~1 level over 1-4% of pixels
plus a few dozen ISOLATED single-pixel coverage flips at quad edges, while every
numeric check — fold, picks — is bit-exact. Pixels
are a property of the rasterizer; the layout is not. Making vendors agree is
not a goal and nothing here tries. The key is deliberately coarser than the
hardware (a 5090 and a 4090 share a set until a diff proves otherwise); each set
carries an `ADAPTER.txt` from `--gpu-profile` naming the exact device and
driver that made it, and the gate prints a NOTE when the live adapter disagrees
with the record, so a driver update that moves a pixel explains itself.
Escalating the key to device level is a change to `GpuProfile::key` alone.

The gate has three states, not two: byte-equal, DIVERGES (the renderer
changed on this hardware — fix or re-baseline by hand), and **no set for this
host's key** — red, with the adoption commands printed. Adoption is still by
hand: look at the frames, run `cargo glyph drift`, copy, record the adapter,
say why in the commit. `drift` is an INSTRUMENT, not a gate: this host's fresh
renders against every OTHER set, reporting differing pixels, max delta, and
whether the high-delta pixels are isolated (edge flips) or clustered (something
has a shape). The day that line stops saying "edge noise" is the day to look at
the shader; until then a cross-vendor difference is expected and uninteresting.

**One frame once said "clustered", and it was looked at (2026-09-07).**
`repo-back-oblique` drifted metal-apple vs vulkan-nvidia by 8.93% of pixels with
236 clustered high-delta — every other view isolated edge flips, 0 clustered.
(At the 2026-10-09 re-adoption it drifts 9.87% with 0 clustered; what removed the cluster was not
traced. The reasoning below still holds for the band.)
Both frames were inspected side by side: identical structure, identical text in
front of the receding column, difference confined to the dense far band where
thousands of coplanar quads overlap and the two rasterizers reject depth in a
different order. That band is the whole point of this view, so it is the frame
where vendors are LEAST likely to agree, and every numeric check is bit-exact
across both. Expected, not a defect — but the instrument was right to make
someone look, and this note exists so the next person does not look twice.
What a set proves is the renderer ON THE HARDWARE THAT MADE IT — a green here on
Linux says nothing about Metal, and `validate` refuses a golden output that is
not keyed.

**`repo-back-oblique` was not byte-stable on Apple TBDR, and the glyph
footprint is per rasterizer since (C35, 2026-10-24).**
- **The symptom.** On the M2 the frame flipped 1-2 px at delta 1 between
  fresh processes. In one process a still camera flickered 63-81 px, and
  frame 0 (what the golden's `--frames 2` captures) sat about 880 px from
  the frames after it. The 5090 rendered it 36 of 36 identical.
- **The cause** (measured; `out/APPLE-TBDR-FOOTPRINT-2026-10-24.md`). It
  was not depth precision and not draw order. A stencil count showed the
  set of fragments passing the depth test identical every frame, one per
  pixel, and the depth buffer identical too. What moved was the winning
  fragment's own `fwidth(glyph_uv)`. That is a difference across a 2x2
  quad, and a quad-mate lane hidden behind a nearer glyph was sometimes
  depth-rejected before shading and sometimes after, with GPU timing, in a
  pass that blends, writes depth and discards.
- **The fix.** Apple-on-Metal takes the footprint from the quad's
  projective map (`glyph_field::Footprint::Analytic`, selected by
  `GpuProfile::glyph_footprint`, derived from each glyph shader in
  `crates/glyph-field/src/footprint.rs`). Every other adapter compiles the
  shader source byte for byte as before: the vulkan-nvidia frames do not
  move, and the 5090 does not pay the 10-17% of fps the analytic path cost it there
  (on the M2 it is faster: 156 → 178 fps oblique, 250 → 316 repo-wide).
- **What it moved, on Metal only** (against the pre-fix renders). 0 to
  35,598 px per frame, all at delta 1, except 73 px of the oblique frame at
  ≥ 16 (max 138). The 43-45 of those at ≥ 64 were traced to two
  hard thresholds the frame happens to cross, and the rest are attributed to
  the same two, untraced. Not a formula error: the
  analytic and hardware `fw` agree to the probe's resolution (±0.6%) at
  99.9995% of covered pixels.
  - Greeking's default hard cut (`em_px <= greek_onset_px`, 10 px): its
    isoline crosses the receding column at y ≈ 803, where `em_px` is
    10.006 under the hardware's finite difference and 9.994 under the
    analytic derivative at the pixel centre, so a pixel flips between the glyph and its full greek bar.
  - The depth-written fringe: a near fragment whose coverage is exactly 0
    is discarded and writes no depth, so whether the far ink behind it shows
    turns on that zero.

  Either threshold amplifies a 0.1% footprint change into a whole-ink step.
- **The witness.** `native/tests/oblique_repeat.rs` renders the pose 12
  frames in one process (`GLYPH_REPEAT_CHECK`), in every field mode, and
  requires every frame equal to frame 0. It is red on the hardware
  footprint on the M2 (mutation `footprint-selection-dropped`,
  `gpu = "metal-apple"`), and runs the unchanged shader everywhere else.
- **Adoption (2026-10-24).** The metal-apple set, pending since 2026-10-11
  (C33, step 2), was re-adopted with this change after visual review of the
  frames. Against the pre-fix renders, every moved pixel is this one cause,
  by construction: the only change is the footprint source.
- **For `drift`.** metal-apple and vulkan-nvidia now differ by a footprint
  formula as well as a rasterizer. That is isolated delta-1 edge noise on
  every frame, and the greek isoline's few whole-ink pixels on this one.

**Golden equivalents: a second field, without a second set (2026-10-09).**
`build.toml [settings] golden_equivalents` lists argument lists under which
every golden view must render its baseline's exact bytes; the gate renders
each view again with each list appended and compares against the SAME PNG
(`PASS  text.png BYTE-EQUAL under <args>`). Its first entry was
`--field-mode derived`: the Derived field renders every golden frame
identically to Instanced on both sets (measured when it was added), so its
upload, storage, vertex-stage Y/Z and edit paths were covered with nothing new
to adopt. Before it, no golden rendered Derived at all, and a Derived edit
defect that emptied a frame (C19, below) was invisible. **Since 2026-10-11 the
plain frames ARE Derived** (the default), so that entry became
`--field-mode instanced`, holding the Instanced field to the same frames until
its crate was deleted (step 3, 2026-10-31). No equivalent is declared today.
A divergence under an equivalent with the plain frame equal is the VARIANT
breaking — never a reason to re-baseline.
`drift` compares the plain frames only.

**Exemptions.** An equivalent that legitimately differs on a frame can
exempt that view (`[[golden_view.exempt]]`, with its why): the frame is
still rendered and its distance printed as a NOTE with the pixel count, an
exempt frame that turns out byte-equal is flagged as a possibly stale
exemption, `validate` refuses an exemption naming no declared equivalent or
no why, and `cargo glyph gates` lists every exemption under pixel-ab — a
named blind spot, priced like the rest, never a quiet drop. None exists
today. (`--field-mode visible` was the second equivalent from 2026-10-10
until the Visible field was deleted on 2026-10-26; five syntax-painted
views were exempt from it until the syntax heuristic's retirement on
2026-10-11.)

**Which view covers what, because the answer is not uniform.** `repo-wide`
renders the default wrap mode (`back` — a wrap costs DEPTH); `repo-down` exists
to keep the non-default row-per-wrap geometry covered, and was added when the
default moved, because otherwise making one mode default silently retires pixel
coverage of the other. `repo-zoom` covers **neither** meaningfully: `alpha.rs`'s
longest line is 24 columns and never wraps in either mode, so that view is
pinning a camera angle, not a layout. `repo-back-oblique` (2026-09-07) is the
camera pitched down over `wide.txt` so its receding column converges up into
`long.md`'s pages: the only frame in which a glyph at one depth overlaps a
glyph at another, and therefore the only one that can see z-ORDER. It was
added when the glyph pass was found to test depth without writing it, so a
later-drawn file painted over a nearer one — and `repo-wide` had carried that
wrong picture in every baseline since `back` became the default, byte-equal
throughout, because a golden cannot tell a wrong picture from a right one.
The `depth-write-off` mutation proves the new frame reddens on that class.
`emoji` (2026-09-10) is the only frame that samples the colour-emoji sheet —
web-era slots re-pointed at it, appended slots, slots the font cannot draw,
and emoji-in-the-font-that-stay-text, all through `--render-file` (a
one-item repo load since 2026-10-11, the CPU text stager before) — so
it is the only frame that can see a cell placement, inset, flip or alpha
error, none of which any numeric gate can see because the layout is
untouched. `emoji-uv-flip` proves it reddens. Expect MORE cross-vendor drift
on it than on text: filtered sampling of a mipmapped sRGB texture is not
analytic coverage, and two rasterizers' filters need not agree to the bit.
The alpha contract those pixels rest on is stated once, in the shader header
of `glyph_field_derived.wgsl` (moved there from the Instanced shader,
`glyph_field.wgsl`, when that field was retired on 2026-10-31), so a
platform whose emoji edges differ while its text does not has a checklist.
`emoji-cluster` and `repo-cluster` (2026-09-20) pin the SEQUENCE PASS — one
frame per path: the former through `--render-file`, the latter through
`--load-repo` (the repo load end to end). Until 2026-10-11 the former was
the CPU text stager's own copy of the sequence pass; both frames run
HyperLayout's since, the one-file load and the five-file one. One line per
sequence class the trie resolves (families, flags, skin tones, keycaps, tag
flags) plus the fallbacks (unlisted chains stay pieces, ZWJ/VS16 zero-width);
the `cluster-static-zero-off` mutation proves they redden. The `emoji` view
pins LEADER mode by hand — its fixture is immutable, and the default flipped
to cluster on 2026-09-22, so its command carries `--cluster-mode leader`
explicitly and the pairing now reads one level up: the default gets its pixel
coverage from the unpinned repo views (g-pick-repo carries no sequences — the
flip moves no pixel there), and leader stays pinned here.
Known cost of the depth-write fix, measured: in the dense far region of
`repo-down`, ~1,400 of 1.6M pixels lose a little ink where coplanar quads
overlap and the later fragment's interpolated depth lands an ulp behind — the
price of a blended pass writing depth, accepted over draw-order visibility.

`repo-highlight` (2026-10-09) is the only frame through the highlight
sidecar (`--highlight`), the byte-range styling path the AST/LSP colouring
will arrive by: `alpha.rs` whole, six spans recoloured and every glyph no
span covers written back at the default colour (`style_file` repaints the
whole file, which is why the syntax paint its command asked for until
2026-10-11 never reached a pixel of it: byte-equal across the retirement).
It is the witness for C19 — Derived's
`write_placements` rewrote whole slots with the row and wrap zeroed, so every
edited glyph left the frame (`derived-placement-row-zeroed`) — under the
Derived equivalent until 2026-10-11, in the plain frame since. Its sidecar is
deliberately out of byte order, which found a second defect when the frame
was made: `style_file` walks runs as byte-ascending and the sidecar parser
never sorted, so an out-of-order span was silently skipped
(`sidecar-runs-unsorted`).

It is also less all-seeing than it looks. The page-extent origin seed was
renderer-affecting and every view stayed byte-equal, because the seed only binds
for an item with zero records and no fixture had an empty file. It can see that
class today only because `native/fixtures/g-pick-repo/empty.rs` was added for
it. **Do not tidy that file away.** Ask what else these frames cannot see —
`--wrap-mode back` on a repo whose files never wrap is the current example,
and a second, proven one: **the far-LOD backdrop tint never fires in any
golden view** — the cameras keep all five `g-pick-repo` files near enough that
no segment substitutes its backdrop quad, so the seg_tint lane is
pixel-invisible. Its byte-level fence lived in the cubecl-fork gate, retired
with CubeCL (2026-10-09), so that lane is currently watched by nothing.

### Retired 2026-09-30, re-gated 2026-10-09

`5e94de8` ("decouple CubeCL … and clean build.toml") removed seven gates and
26 mutations. Three served only the retired engine (engine-suites,
engine-check, and its Mojo halves). Four checked pure-Rust paths whose
instruments kept shipping and kept passing, run by nothing for nine days;
they came back as reference-port, repo-verify(-direct) and
cubecl-chain/-fork (the last two retired again on 2026-10-09 with the CubeCL
engine itself, repo-verify(-direct) on 2026-10-26: HyperLayout against
itself, which no mutation could make fail; their corpus, `native/fixtures/cubecl-fork/`, stays, read by
hyper-oracle), and the check that never existed — HyperLayout against
the oracle — arrived with them, red. In those nine days HyperLayout became the
only engine, and nothing compared it to anything but itself.

The lessons these gates taught stay true and are the pattern for any new one:
**a check must refuse to pass having compared nothing** (the reference fails
if nothing was in domain, STRICT refuses an unexercised bucket, the parity
script refuses a corpus of the wrong size), and a count that quietly drops is how a check goes
vacuous without going red — quote the volumes. And a gate that compares an
engine to itself is a determinism check: say so in its `blind_to`.

### What the whole battery cannot see

Worth holding in one place, because each check's blind spot is defensible alone
and the union is not:

- **Each glyph footprint is seen in pixels on one rasterizer only** (C35,
  2026-10-24). The analytic footprint (Apple TBDR) reaches pixels only on
  metal-apple, and the hardware one only on every other key. On the 5090
  the analytic form is held by its naga tests alone: it compiles, reads the
  viewport at FrameUniform's offset, and takes no hardware derivative.
  Determinism with hardware derivatives on a TBDR part other than Apple's
  (Mali, Adreno, PowerVR) has never been measured.

- **The device path past the emitter.** Since 2026-10-09 hyper-oracle runs
  the device Pass 2 (`layout_hyper/pass2_device.rs`) into host memory and
  holds it to the oracle; what happens to those bytes afterwards (the
  staging copy into VRAM, the buffer chunking, the Derived vertex stage's
  Y/Z) is seen by pixels alone.
- **The atlas trie's VALUES.** Every oracle comparison runs on the fixtures'
  synthetic tries; hyper-oracle runs both sides on the atlas trie, so a wrong
  advance in `codepoints.bin` moves both sides together.
- **Nothing executes the benches.** `tools/bench_hyper.py` and `resolve-bench` (crates/glyph-scene-graph) are run by hand; the latter at least holds its resolved world rows to the chain walk after each case.
- **`tools/preview_glyphs.py` and `repro_pick_oblique.py`** are manual tools,
  run by **zero** checks, so the oblique-pick repro is exercised by nothing in
  the battery. (`tools/verify_atlas.py` was on this list until 2026-10-11; it
  is the atlas-verify gate now. What the atlas's curves DRAW is still seen by
  pixel-ab alone.)
- **`--layout-mode library` renders in no golden view** (2026-10-10; a
  probe, `native/src/library.rs`). Its arithmetic is held to the JS
  scheme's numbers and its scene binding (group rows, page turns) by
  `library::tests`; its pixels, the page faces and the animation path past
  the group rows are seen by nothing. Candidate frames and the commands
  that made them are in `out/LIBRARY-LAYOUT-FINDINGS-2026-10-10.md`. Its
  bounding regions (E20, `glyph_scene/regions.rs`) are held to the tree
  cull's boxes, a brute-force pick and (read back from the device) their
  boxes carried through their directories' worlds by `regions::tests`,
  and seen in pixels only by `tests/library_regions.rs`'s one-region
  on/off comparison on `g-pick-repo`; their depth order against the glyph
  pass is seen by nothing.
- **Tab stops wider than one cell have no oracle** (2026-10-11). The JS
  oracle and the fixture corpus know only one-cell tabs, so a wide stop is
  held to this tree's own serial fold and its independent twin
  (`text::reference_layout`) and nothing recorded; `fold::TabWidth::tab_cells`
  is shared by every engine and every witness but that twin. No golden view
  lays a stop wider than one cell, so their pixels are `tests/tab_stops.rs`'s
  three-field agreement and nothing more.
- **The terminal wall (`native/src/wall/`) has eight golden views and no
  windowed gate** (golden views since 2026-12-03: `wall-split`, `wall-tile`,
  `wall-fullscreen`, `wall-mixed`, `wall-labels`, rendered offscreen by
  `--wall-golden` from fixed `native/fixtures/wall-replay/*.vt` through the
  real `wall.*` verbs, adopted on metal-apple and vulkan-nvidia (since
  2026-12-11 `wall-split` draws a stacked column and `wall-tile` a tabs
  column, `wall-mixed`, `wall-labels`, `wall-edges` and `wall-chips` columns;
  those six were re-adopted on vulkan-nvidia on 2026-12-11 after a look at each,
  and wait on metal-apple); `wall-edges`,
  the graph's bundled edges and a message caught in flight, and `wall-clips`,
  a ribbon between two clips with its tie marks and a ghosted pinned clip,
  since 2026-12-04; `wall-chips`, an agent team's header with its members'
  open tasks as chips, one hovered, since 2026-12-05; adopted on metal-apple).
  They see the wall's chrome, layout and cells in those eight layouts only: nothing live
  (termd, input, resize timing, the window, egui panels) reaches them. Its crate unit tests
  (`term-cells`, `termd-client`, `glyph-vt`, `glyph-font`, `wall-core`,
  `wall-control`, `wall-agents`, `term-session`) and `native::wall::*` unit/GPU
  tests (including offscreen `WallRenderer` cell/shape/chrome renders and
  headless egui panel passes) run inside `cargo-test`, and `cargo-build`,
  `cargo-clippy`, `cargo-fmt`, `cargo-doc`, `cargo-check-no-ui` (every feature rung), and
  `orphans` check its code; `tools/wall-smoke.sh`,
  `tools/wall-smoke-text.sh`, `tools/vt-diff.sh`, `tools/wall-perf.sh`, and
  `tools/wall-bundle.sh` and `tools/wall-install.sh` run outside `build.toml`.
- **PROVENANCE.md's prose is generated but only partially validated.** The
  fixture count is READ FROM build.toml at generation time — the generator
  refuses to write an unverifiable number — but the rest of the prose is
  hand-written inside `tools/vendor-manifest.py` and nothing re-validates it;
  the vendor-hashes gate only ever compares hashes and re-derivations.

### Earning a green

A pass is a claim about a counterfactual, so test the counterfactual: break what
a check watches and confirm it reddens. From 2026-09 to 2026-11-24 that was
mechanical (`cargo glyph prove` and its declared mutations, retired: § The
tool); now it is done by hand, for the check you are adding or changing:
make the edit that should break it, run the gate, read that it went red for
the reason you meant, and put the edit back. A number in prose that describes
the tree is a number that rots; the tool prints the live one. Three times this repo shipped a check
that could not fail — a gate asserting on float noise, a ceiling constant no test
protected, and a fixture checksum comparing bytes guaranteed identical before the
command ran. Every one was caught by execution; not one by inspection.

And **a break that produced no failure proves nothing until you know it
landed.** "I broke it and nothing failed" and "I failed to break it" print
identically. Assert the edit applied, then read the result. Equally: a source
scan is worth exactly what its match set is worth — "no grep match" is not "does
not exist," which has produced a wrong conclusion here as recently as
2026-09-06. A measurement can be undone before it is read, too: `cargo run -p
glyph` re-serializes `Cargo.lock` before the runner hashes it, so a lockfile
perturbation "proves" nothing that way (2026-10-09) — run `target/release/glyph`.

There is a THIRD outcome, beyond "landed" and "failed to land": **landed in a
region nothing reads.** Measured 2026-09-06 — resolving an out-of-range
codepoint to a real trie block instead of the shared missing block left every
check green but one, because no fixture in the corpus carries an F5–F7 lead
byte; only `fixtures/overflow-leads.txt` reaches that branch. So a break
is judged by the CONSUMER it perturbs, not just the defect it stands for, and
"the gate stayed green" is a claim about the corpus until you have shown the
broken line is on a path the corpus walks.

A cross-form comparison is blind to a fault inside a function both forms
share. Measured 2026-09-06: the wrap rule counting the terminating newline's
own row (`phantom-row`) reddened the oracle-backed fixture comparison and left
the serial-fold-versus-scan comparison green, because both forms call
`rows_for_line`. Only the oracle can see a shared defect.


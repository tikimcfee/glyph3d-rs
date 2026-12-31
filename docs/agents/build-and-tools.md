# Build, the tool, and tools

Moved out of root `AGENTS.md` on 2026-12-05 (t37). § Build, § The tool and § Tools, unchanged.

## Build

```sh
cargo build --release -p glyph3d-native   # the renderer
cargo test --workspace                    # every test binary + WGSL validation
cargo run -p glyph -- validate            # build.toml against its schema
```

The layout engine is `HyperLayout` (`crates/glyph-layout/src/layout_hyper.rs`): a parallel,
cache-blocked CPU layout written with Rayon, writing the Derived field's
slots into host blocks that are the field's chunks (device-direct emission,
the Instanced field's, was retired with it on 2026-10-31).

**Performance characteristics:**
- Flagship corpus: the retired JS repo, glyph3d-js (1,306 files, 97.0 MB source,
  95.2 million glyph instances) loaded and laid out in **~168 ms** backend (576.9 MB/s) /
  **~177 ms** total visual init in `--color-mode flat`, and **~215 ms** backend (450.9 MB/s) /
  **~226 ms** total visual init in `--color-mode syntax` on Apple Silicon Metal.
  These figures are from late 2026-09, before C22's windowed staging; they have not been
  re-measured since. `--color-mode` itself is RETIRED (2026-10-11, with the
  syntax heuristic): every load now paints flat, so the flat figure is the
  one that describes today's load path, and the syntax figure is history.
  `tools/bench_hyper.py` reproduces the flat one; re-measure before quoting.
  Benchmark tools read its location from `GLYPH_FLAGSHIP_REPO`; nothing in the
  tree hardcodes where a checkout lives.
- CubeCL, the GPU compute-layout engine (`--repo-engine cubecl`), was RETIRED on
  2026-10-09. Its kernels ran at memory speed, but its upload, shader compile and
  launch overhead never beat HyperLayout, and HyperLayout's host staging recovers
  its one discrete-GPU advantage. The measurements and the case are in
  `out/GPU-DIRECTION-2026-10-09.md`; the GPU's next role (laying out only the
  visible lines from resident bytes) shipped as the visible field mode on
  2026-10-10 and was deleted on 2026-10-26 (draw-only hosts need no compute).
- Colour is byte spans, never guessed: `ByteSpan` and `Paint::ByteSpans` carry
  byte-range colour from AST/LSP analyses (the `--highlight` sidecar, the
  seam's style runs). Every load
  paints flat; the lexical syntax heuristic that guessed keywords, strings
  and comments at load (`Paint::SyntaxHeuristic`, `--color-mode syntax`) was
  retired on 2026-10-11 (decision: "it should be gone in general"), and with it
  the agent cards' comment-line guess in shown source.
- Modularized renderer: `glyph_scene.rs` is factored into `setup.rs`, `pipelines.rs`
  (composite) and `render.rs`; a frame is two halves (2026-10-26): `frame.rs`'s
  `GlyphScene::prepare_frame` computes it on the CPU into a `FrameData` with
  no wgpu type (`SceneLike::prepare_frame` for a host holding a boxed scene),
  and `render.rs` uploads and draws that; any host with its own renderer draws
  the same `FrameData`. The glyph field itself — slot storage, upload, glyph
  pipeline, WGSL — lives behind the `GlyphField` trait in `crates/` (one crate per
  render mode, chosen with `--field-mode`; the scene never touches slot bytes).

**Build profiles** (2026-11-01). `Cargo.toml`'s `[profile.release]` is
incremental, with line tables and no LTO: measured separately on workstation and
the M2, both landed on those three, every golden byte-equal, and a one-line
edit's build went from 18 s to 2 s (workstation) and 62-96 s to 3-4 s (M2).
Full debug info for a debugger: `CARGO_PROFILE_RELEASE_DEBUG=true`, which
marks the products stale. A machine that ever needs different settings gets
`.cargo/hosts/<host>.toml` (`hostname -s`), selected per checkout by an
untracked symlink, `ln -s hosts/<host>.toml .cargo/host.toml`, which
`.cargo/config.toml` includes (optional). A worktree nested in a checkout
inherits the checkout's selection through cargo's ancestor configs; a sibling
worktree needs its own link, and `cargo glyph` prints a NOTE when this host
has a profile its checkout does not select. None exists today. A host file
may change how the build is made, never what it computes: it lands with a
full `cargo glyph test` green on that host, every golden byte-equal, and says
what it measured.

**The install profile** (2026-12-19). `[profile.dist]` is what `cargo glyph install` and
`cargo glyph bundle` build: `release` with `incremental = false`,
`codegen-units = 1` and `lto = "thin"`. The release profile's 256 incremental units and
`lto = "off"` are what make an edit rebuild in 2 s, and they are also why nothing is inlined
across a unit. Measured on the Linux workstation, both built from one tree and run alternately
under the same load, release to dist: glyph-vt's parser 208 to 774 MB/s on plain text, 181 to
252 on SGR-heavy output, 155 to 215 on full-screen redraws
(`cargo run --profile dist -p glyph-vt --example vt_bench`); a Stage session worker applying a
flood of `CELLS` frames 21% to 14% of a core; `glyph3d-stage` 187 to 129 MB. The terminal
bodies of one scene, captured from each build with `stagectl shot`, were pixel-equal. The cost
is the build: 77 s cold and about a minute after a one-file edit (glyph-host is one unit), so
`--fast` installs the release build for a Stage that is only being tried. Nothing else builds
`dist`: the checks and `cargo glyph` run `release`, so a change is still tested as it was.

**How a dist build is made** (2026-12-21). Through `cargo glyph dist` (`glyph/src/dist.rs`),
whose build `cargo glyph install`, `cargo glyph bundle` and `cargo glyph release` all run, so that a Stage
that leaves the machine that built it does not name that machine. Three things do it, and the
build is checked afterwards: `--remap-path-prefix` for the home directory, cargo's home and the
checkout (the panic locations of registry and git dependencies are absolute paths), and for
the toolchain's own sources to `/rustc/<commit hash>`, which is how the prebuilt standard
library already spells them (no private path, but generic code instantiated here otherwise reads
as wherever this host unpacked `rust-src`: 64 such strings to 1, a search path Stage means to
have);
`--cfg glyph_dist`, under which `glyph_text::checkout_root` compiles no path in and reads the
checkout from the `tree` line of an install's `BUILD` stamp instead, so an install made from a
checkout still finds it and a portable release has none; and the profile's
`strip = "debuginfo"`, since on macOS the debug map names every object file under `target/`.
Then each binary is read back and the build fails if the home directory or the checkout is
still in it. Measured on the macOS laptop, one `glyph3d-stage` before and after: 610 strings
naming the home directory to 0, 136 object-file entries in the debug map to 0, 23.2 to 21.7
MB; the build was 2 min 28 s cold and 1 min 39 s after an edit to `glyph-text`. The flags are
the same for every dist build, so an install and a release share `target/dist`; `cargo build
--profile dist` by hand uses others, rebuilds the profile, and leaves the paths in. A dist
backtrace names functions and not lines; a panic's own message still gives its line.
`cargo glyph dist --check FILE...` reads any file for the same paths without building. It
looks for the home directory, and for the checkout only when that is not under the home (the
home then finds it); its count is occurrences, 910 in the binary that had the 610 `strings`
lines above. `cargo glyph dist --portable` additionally overrides the Linux `x86_64` linker with
`ld.lld` (emitting `-C linker=<clang> -C link-arg=--ld-path=<ld.lld>` when both `clang` and
`ld.lld` are on `PATH`, or `-C link-arg=-fuse-ld=lld` on gcc-only hosts; Cargo joins host
`target.<triple>.rustflags` before `target.'cfg(all())'.rustflags`, so this supersedes host `Wild`
without losing `--jobs-frontend`) and verifies via a pure-Rust ELF64 `PT_NOTE` parser that no
`GNU_PROPERTY_X86_ISA_1_NEEDED` bit above `x86-64-v2` (`x86-64-v3`/`x86-64-v4`) was emitted.
`cargo glyph dist --portable --check FILE...` runs both the machine-path and portable ISA checks
on existing binaries without building; `cargo glyph release` enforces the portable guard
automatically for Linux tarballs on both Stage binaries and bundled `g3d-termd`.

**Opt-in LLVM PGO (`--pgo`, 2026-12-31).** `cargo glyph dist --pgo`, `cargo glyph install --pgo`,
and `cargo glyph bundle --pgo` run a 3-stage profile-guided build on top of `[profile.dist]`:
Stage 1/3 compiles the non-shipped trainer (`crates/glyph-host/src/bin/glyph-pgo-train.rs`) into
isolated `target/pgo-gen` (~1.2 GiB, kept under `target/` for warm Stage-1 reuse and removed by
`cargo clean`) with the exact same `-p glyph-host -p glyph-port -p glyph-desk` feature set and
`dist_rustflags` plus `-C profile-generate=target/pgo-data/build` (keeping build-script and
proc-macro `.profraw` files out of the trainer directory); Stage 2/3 runs the deterministic
headless CPU workload (~1 s: `HyperLayout`, `walk_repo`, `glyph-vt`, `UiSlab`/chrome,
`FuzzyScratch`, `WmState`, `StageCamera`, PNG and `ControlPort` codecs) into
`target/pgo-data/train/train-*.profraw` and merges only those via `llvm-profdata` (probing
rustc sysroot `llvm-tools`, `PATH`, then `xcrun` — Linux uses system `/usr/bin/llvm-profdata` when
LLVM majors match, while macOS needs `rustup component add llvm-tools` because Apple LLVM lags
nightly rustc); Stage 3/3 builds `target/dist` with `-C profile-use`, checks `0` machine-path
leaks, writes `target/dist/.pgo` (cleared by plain `dist`), and removes `target/pgo-data`.
Installed `BUILD` stamps read `target/dist/.pgo` so both `install --pgo` and `dist --pgo &&
install --no-build` stamp `profile dist+pgo`. Measured on Linux x86_64 (`nightly-2026-12-31`,
`Wild 0.11.0`, clean trainer-only profile): `glyph3d-stage` shrinks `31.3` to `27.5 MiB`
(`-12.2%`), cold and warm runs produce identical `1`-file merged profiles (`21.7 MiB`), and the
Stage CPU suite runs `-10.8%` faster at the uncontended floor (`-25.2%` median wall / `-8.0%`
retired instructions on `hyper-oracle`).

**What a release owes its dependencies** (2026-12-21, `glyph/src/thirdparty.rs`). Two tools,
both built by `pixi run setup`. `cargo glyph notices` runs cargo-about (`about.toml`,
`about.hbs`) and writes `THIRD-PARTY-NOTICES.txt`: each crate linked into `glyph3d-stage`
(whose graph holds `stagectl`'s) for this host's platform, with the text of the licence it is
used under, 263 crates on macOS arm64. It is offline and locked (`--frozen`), fails on a crate
whose licence is not in `about.toml` or cannot be found, and refuses a result that lists
nothing. Where a crate packages no licence file cargo-about can read (27 of them), its entry is
the licence's standard text with the crate's name and repository, not its own copyright line.
`cargo glyph audit` runs cargo-deny against `deny.toml`: advisories, yanked versions
(`yanked = "deny"`; a warning by default), the licence list, the source list. It fetches the
advisory database, so its answer changes without a commit here; that is why it is no gate of
the battery, and why `cargo glyph release` runs it before it builds anything. An advisory that
does not stop a release is an entry in `deny.toml`'s `ignore` with its reason. Both tools tell
this workspace's crates from third parties by `publish = false`, which a test holds every
manifest to.

`g3d-termd` and `g3d` are built in their own repository from their own lock file, so neither
tool here reads their graph. `make` there builds them without machine paths, `make notices`
writes `g3d-termd-THIRD-PARTY-NOTICES.txt` beside them (their crates, and the native code
libghostty-vt links), and `make audit` holds their graph to that repository's `deny.toml`. A
release carries both notices files: the macOS bundler with `--portable` and the Linux tarball
refuse `g3d-termd` binaries that name this machine, and refuse to go without their notices.

**The dependency graph is declared in `build.toml`** (artifact, input globs,
build command, class) and executed by `glyph` (`glyph/src/`: `manifest.rs` the
types, `gates.rs`, `golden.rs`, `products.rs`, `main.rs` the CLI). The baseline PNGs are class **golden**: verified,
never built — the runner refuses. Red on any compiler warning, test failure or gate mismatch.

## The tool

```sh
cargo glyph build          bring the renderer up to date
cargo glyph test           run everything; nonzero if anything is wrong
cargo glyph test --inner   after each change: every gate but the merge tier
cargo glyph test rust      only what you changed: rust | render | corpus
cargo glyph test --frozen  assert currency instead of building it
cargo glyph run --demo     build if stale, then launch the renderer; arguments
                           pass through, and none prints help (--launcher
                           opens its terminal launcher)
cargo glyph dist           build Stage as an install and a release run it, with
                           no path into this machine left in it (§ Build; add
                           --pgo for 3-stage LLVM PGO, --portable for <=x86-64-v2,
                           or [--portable] --check FILE... to inspect existing files)
cargo glyph bench-rebuild  isolated rebuild timing and cache-contract harness on
                           glyph-text+glyph-layout (--out JSON, --compare,
                           --candidate, --fail-on-regression)
cargo glyph release        build, checksum, tag and publish a signed GitHub
                           Release; a dry run until --apply
cargo glyph notices        write the third-party notices of the Stage built
                           here (cargo-about; --out FILE)
cargo glyph audit          advisories, licences and sources of the dependency
                           graph against deny.toml (cargo-deny; needs network)
```

`run` executes in YOUR directory, so a file argument means what it says relative
to where you typed it. The checks `cd` to `native/` because they pass
native-relative fixture paths deliberately — that is their business, not yours.
The `cargo glyph` alias is repo-scoped (it lives in `.cargo/config.toml`), so
from outside the workspace call the binary directly:
`<repo>/target/release/glyph3d-native --load-repo .`

**The alias works in nested worktrees too** (`.claude/worktrees/<name>`,
since 2026-10-09). Cargo merges `.cargo/config.toml` from every ancestor
directory and concatenates alias ARRAYS, so there the tool receives
`run --quiet --release -p glyph --` before its verb; it strips every leading
copy (`strip_doubled_alias`, pinned to the config by a test). Keep the alias
an array: a string is not merged, but a checkout on one form and a worktree on
the other make cargo refuse to load its config at all (measured).

**Use it rather than the pieces.** Do not hand-run `cargo build`, the `tools/`
scripts, or the binary's own check flags in place of a gate: the ordering
between them is exactly what the tool exists to hold for you, and getting it
wrong is how a stale binary once made a check test the previous build for a
day.

- **Scope is an argument, not a verb.** The scopes answer "I changed X, what
  should I run": `rust` (native/, crates/, glyph/), `render` (layout, shaders,
  anything that moves a pixel), `corpus` (fixtures, generators, vendored
  inputs). Every verdict line says how many gates ran ("5 of 15 gates ran,
  scope rust"), and a selection of ZERO gates is refused as `CHECK-ALL:
  NOTHING RAN`, never green: a scope once outlived its last gate and printed
  ALL GATES GREEN over nothing until it was removed (2026-10-09).
- **The gates run at once** (2026-10-26, `glyph/src/schedule.rs`), each a
  child `glyph gate`, their output printed in `build.toml` order as each
  finishes. A gate waits only for an earlier gate that provides an artifact
  it `needs`, and never beside a gate either one declares `apart_from`:
  pixel-ab is apart from cargo-test, whose GPU
  integration binaries were measured to slow a pixel-ab beside them from
  7 s to 21 s, so overlapping them saved nothing; hyper-oracle, CPU-only since its Visible tier went, runs
  beside everything (measured: no cost either way);
  cargo's lock orders the cargo gates sharing `target/`. The run ends with a
  TIME line: wall, products, gate seconds summed, the slowest. Measured on
  the 32-core Linux host under sibling load, at the end of the branch that
  brought it (`out/GATETIME-2026-10-26.md`): a full run after a one-line
  edit in `native/src` 53 s (111 s serially), with nothing changed 27-41 s
  (95 s).
- **A red gate keeps its evidence** (2026-10-26) under
  `target/glyph-scratch/kept/`, named by time, process and what, and
  prints the path: the child gate's whole output, the whole output of the
  command that failed under it (each failing test binary's, not just its
  FAILED lines), and a diverging pixel-ab frame. A flake seen once can be
  read afterwards; one was lost before this existed.
- **Every process a gate runs is bounded** (2026-11-01,
  `glyph/src/bounded.rs`): each test binary, each golden render, and each
  `kind = "cmd"` gate's command (hyper-oracle, the corpus scripts), by
  `build.toml [settings] process_timeout_secs` (600). Past it the process
  is killed with every process under it, the gate goes red naming it
  (`FAIL  <binary> timed out after N s`, then each test it never finished
  as `still running: <test>`), and its output is kept. On Linux, before the
  kill, the kept file gets each process's threads (name, state, CPU
  seconds, the kernel function a sleeping one waits in) and the stacks of
  every thread of the processes at the bottom of the tree: they are sent
  SIGABRT and systemd-coredump records the stacks `coredumpctl info`
  prints. That is how a stack is had where gdb cannot attach (workstation's
  `kernel.yama.ptrace_scope` is 1). Until then nothing was bounded: on
  workstation on 2026-11-01 the renderer's unit-test binary stopped making
  progress four times in half an hour (one GPU test at 100% CPU, four
  more waiting on it), and a run held the battery 353 s until killed by
  hand. The device's own waits fail first, at `[gpu] wait_timeout_secs`
  (60, config/defaults.toml), panicking with the wait's name
  (`glyph_gpu::wait_for`). Not bounded: the compiles (products, the
  cargo gates, the test build) and committed-artifacts' generators; and
  inside wgpu, a queue's
  wait for idle on drop and device creation, which only the process limit
  reaches. That is where the 2026-11-01 hang was: caught again by this
  limit the same day, its core showed the renderer lib's GPU tests in
  TEARDOWN (one in `vkDestroyDevice`, a driver thread of its device
  spinning at 100% CPU in libnvidia-eglcore under the test's inherited
  thread name, the rest blocked on the Vulkan loader's mutex in
  `vkDestroyInstance`): concurrent device teardown in one process, NVIDIA
  615.78.08, at load 2.
- **Two tiers, declared per gate.** `tier = "inner"` gates are what
  `--inner` runs after each change; `tier = "merge"` gates run only in a
  full `glyph test`, and `--inner` names each one it skipped. The merge
  tier is the compiler's diagnostics — warnings, clippy, rustdoc, the
  no-default-features builds, orphan modules: they judge the code's form,
  not what it computes — and the corpus checks (committed artifacts, the
  atlas, vendored hashes), whose inputs a renderer change does not touch.
  Inside pixel-ab, `[settings] golden_equivalents_merge` can put a golden
  equivalent in the merge tier too (test diet step 6, 2026-10-26: the
  `--field-mode instanced` one, until that field's retirement on
  2026-10-31; none today). An `--inner` verdict says "not a landing run";
  land on a full one.
- **`test` builds; `--frozen` refuses to.** Building is the iterating intent.
  `--frozen` is the validating intent: if something is stale, that IS the
  finding, and a check that silently rebuilds could never report it.
- **Mutation testing is retired** (2026-11-24). `cargo glyph prove` applied
  each `[[mutation]]` declared in `build.toml` (115 at the end), required its
  gate to redden for the stated reason, restored byte-exact and reported
  coverage; retired on 2026-11-24 (the record is git history before that date).
  What it taught still holds (§ Earning a
  green): a check is a claim about a counterfactual, and the way to know it
  can fail is to break what it watches and watch it go red, now by hand.
  `GLYPH_RENDERER` (default: the built product) is still the renderer every
  gate command, script and golden render reads, and `GLYPH_SCRATCH`,
  `GLYPH_SWEEP` and `GLYPH_GOLDEN_VIEWS` still move or narrow a run's scratch,
  renders and views.
- **`cargo glyph gates`** prints what each check compares and cannot see;
  **`graph`** the artifact graph; **`validate`** the manifest against its schema;
  **`bench-rebuild`** (`glyph/src/bench_rebuild.rs`) clones `HEAD` (not
  uncommitted working-tree edits or untracked `.cargo/host.toml`) into an
  isolated scratch dir outside the checkout, measures `cold`, `noop`, `wt_cow`,
  `edit_leaf`/`revert_leaf`, and `edit_mid`/`revert_mid` on `glyph-text` +
  `glyph-layout`, verifies Cargo freshness and `.rmeta` SHA-256 contracts, and
  gates Schema-1 JSON comparisons (`--compare`/`--candidate`/`--fail-on-regression`).

**Run it in a worktree if anyone else is working in this repo.** It reads the
WORKING TREE, not HEAD, so another thread's uncommitted edits fail your checks
and tell you nothing about your own change. This has happened. It is a
property of the runner, so it applies just as much to tooling work —
`native/AGENTS.md` has the worktree setup commands.

Everything the tool does is declared in `build.toml` and typed in
`glyph/src/manifest.rs`. A key the code does not know is a parse error; a field the
code does not read is a `dead_code` warning against a zero-warning gate. That is
deliberate: this repo shipped a manifest whose `needs` edges were declared and
read by nothing at all.

## Seeded worktrees

For several builders on one host (2026-12-05, the t40 refactor pass, which ran three to five at once).
A fresh worktree's first build is the whole workspace; cloning a warm `target/` makes it seconds, but a
naive clone is wrong in three ways, measured:

1. `cargo glyph` reads `<checkout>/target` (and refuses another `CARGO_TARGET_DIR`), so the clone goes
   into the worktree's own `target/`, never a shared directory.
2. Units cargo finds fresh keep the paths they were compiled with: `env!("CARGO_MANIFEST_DIR")`,
   `CARGO_TARGET_TMPDIR`, `CARGO_BIN_EXE_*`. Measured: in a seeded worktree, `cargo glyph build` built
   the SEED checkout, because glyph's `root()` is one of them. The sources that use them are touched.
3. Cargo's fingerprints hold absolute paths to files outside a package (the workspace `Cargo.toml`,
   `config/defaults.toml`, test corpora). They are rewritten to the worktree's path, which only an
   equal-length path keeps valid in cargo's binary dep-info: hence NAME's 4 characters, `seed`'s length.

Then files equal to the seed's revision take the seed checkout's mtimes, and changed files are touched
last. `cargo glyph wt start` does all of it, after `cargo glyph wt seed-refresh` when the seed's recorded revision
(`../<repo>-seed/target/.seed-rev`) isn't `origin/main` or `rustc --version` differs from
`../<repo>-seed/target/.seed-rustc`: no timer, the first worktree after a landing or toolchain upgrade
pays the refresh, serialized against concurrent `wt start` clones via `.git/glyph-seed.lock`. The clone is copy-on-write (btrfs/XFS reflink on Linux, clonefile on macOS APFS), so
a warm `target/` costs nothing until it is rebuilt. A naive clone without 2 and 3 is safe only while
every workspace crate rebuilds once anyway (new mtimes everywhere); pinning mtimes without 2 and 3 is not.

`cargo glyph wt seed-refresh` keeps `../<repo>-seed/target` lean automatically (and `wt start` invokes it
with the same safe defaults):

- Before warming, it wipes `target/` when `--clean` is passed, when `rustc --version` differs from
  `../<repo>-seed/target/.seed-rustc` (catching both toolchain upgrades and legacy seeds without
  `.seed-rustc`), or when `target/` exceeds `--max-gib` (default `32` GiB; `0` disables size-based
  auto-clean), then stamps `.seed-rustc` ahead of warming so a failed warm keeps its partial progress.
- After warming and the path-leak check, it strips `incremental/` directories under `<profile>/` and
  `<triple>/<profile>/` (preserving Cargo `.fingerprint/` freshness for CoW clones; pass
  `--keep-incremental` to retain them), logs the freed and final sizes (warning if fresh `target/`
  exceeds `--max-gib`), and stamps `.seed-rev`.

Measured on a 32-core host with the seed current (pre-strip baseline with incremental retained): a new
worktree in about 6 s; its first clippy 3.6 s, `cargo glyph build` 25 s (the path-baking units rebuild);
a one-line edit in a leaf crate then costs about 1-2 s of clippy (after `incremental/` stripping, the
first edit of a workspace crate in a fresh worktree populates its own incremental cache once). `cargo glyph gpu-run CMD` takes a per-repository lock, because
several GPU suites at once on a GPU shared with other work fail with out-of-memory.

## Tools, and how to read and edit code with them

**`pixi.toml` is the one declaration of optional host dev tools** (since
2026-10-11, when `mise.toml` and the `justfile` were retired into it; no gate
in `build.toml` depends on `pixi` or Python — committed artifact and atlas/vendor
gates run directly via `build.toml`'s `{glyph}` self-exec placeholder). `pixi install`
brings up what conda-forge carries: ast-grep, difftastic, nextest, samply. `pixi run setup`
builds the cargo-only tools into `.pixi/cargo-tools`: cargo-about and cargo-deny, which
`cargo glyph notices` and `cargo glyph audit` look for there before PATH, and naga-cli
pinned to `Cargo.lock`'s naga (cargo-modules, the orphans gate's tool until 2026-10-26,
went when the gate began reading rustc's dep-info). Under `pixi run` both sets are on PATH.
**Rust and rust-analyzer stay per host**, so rust-analyzer matches the host's rustc
(`rustup component add rust-analyzer`, or `brew install rust-analyzer` where
Rust came from Homebrew). `pixi task list` shows the doors: `check [scope]`,
`test` (nextest), `profile`, and the `cargo glyph` generators.

Reading and editing, in order of preference (measured 2026-10-11,
`out/AGENT-TOOLING-2026-10-11.md`):

- **The LSP first** (rust-analyzer, Claude Code's LSP tool): definitions,
  references, hover, call hierarchy, `documentSymbol`. Read-only; it does not
  rename. A cold start indexes for about 30 s, and an empty answer before then
  means nothing. `documentSymbol` puts a symbol on its doc comment's first line,
  where a position query finds nothing, so aim at the item's own line. Its
  check-on-save builds into `target/debug`. Every gate runs `--release` (or its
  own target dir), so no gate waits on rust-analyzer's lock. A project
  `rust-analyzer.toml` cannot move that check: rust-analyzer reads its flycheck
  config with no source root, which skips project files
  (`out/AGENT-TOOLING-2026-10-11.md`).
- **`agent code outline <file.rs>`** (from `rmuxai`): every item with its exact start-end lines
  (replaces the retired ast-grep outline helper).
- **ast-grep** for syntactic sweeps and rewrites: a dry run by default, `-U`
  applies. Its matching is untyped (every `.records()`, whatever the receiver),
  and **it does not see inside macro or attribute token trees** (`assert!`,
  `format!`, `vec![]`, `#[cfg]`). After a rewrite, the witness is the compile
  and `cargo glyph test rust`, not the diff.
- **`rust-analyzer ssr`** resolves paths, but writes in place with no dry run.
  Run it on a clean tree, then read `git diff`.
- **`rg`** for prose, comments, WGSL and TOML. A grep is worth exactly its match
  set (§ Earning a green).
- **`naga <file.wgsl>`** for a fast shader check while editing. The witness is
  still cargo-test's naga tests, and only pixel-ab sees what a shader draws.
- **`difft`** to read a diff by syntax rather than by line.


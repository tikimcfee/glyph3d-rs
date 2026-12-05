//! layout.rs — THE LAYOUT SEAM: one contract, every backend behind it.
//!
//! Everything that lays glyphs out passes through the types here, and the
//! shape of these types is the point: each backend is an *implementation* of
//! this contract, so getting it wrong means writing every backend twice.
//!
//! WHY THE SEAM IS SHAPED THIS WAY. The obvious contract between a layout
//! backend and the renderer is `-> Vec<GlyphRecord>`: a CPU-owned array of
//! every glyph's position, carried home in full. A device backend under that
//! contract measures readback bandwidth, not its kernels — 36 B of output per
//! source byte (~864 MB for a 24 MB repo) crosses back to the host every load,
//! and a GPU layout benchmarked that way read ~100 MB/s flat from 4 MB to
//! 24 MB for exactly that reason.
//!
//! Because everything the CPU actually did with those bytes was:
//!
//!   1. drop the blanks             — a stream compaction
//!   2. repack 32 B → 48 B          — a copy that inserts padding and paint
//!   3. min/max the positions       — a reduction
//!
//! ...and then hand the result straight to a GPU instance buffer. A filter, a
//! memcpy and a reduction, all three of which the device can do without ever
//! telling the host a single position. What the host genuinely needs back is
//! WHERE THINGS ARE — slot ranges, counts, extents — not what they are:
//! picking sends a coordinate and gets one id, a highlight is a range and a
//! write, a group move is one 80 B row. Metadata, measured in bytes.
//!
//! So the seam is stated as **fill this arena, return counts and ranges**:
//!
//! ```text
//!   caller  ──[ LayoutItem: bytes + params + paint ]──▶  backend
//!   caller  ◀─[ ItemPlacement: slot range + extents ]──  backend
//!   caller  ────────[ &mut GlyphArena (destination) ]──▶  backend
//! ```
//!
//! The arena is passed IN and owned by the caller, so a backend never decides
//! where the glyphs live. On the host it is a `Vec<GlyphInstance>`; the point
//! of naming it a destination rather than a return value is that the
//! device-resident path replaces its interior with a device buffer without
//! moving a single call site.
//!
//! WHO IMPLEMENTS IT ([`LayoutEngine`]):
//!
//! | backend | module | `--repo-engine` | target |
//! |---|---|---|---|
//! | `HyperLayout` (parallel CPU, Rayon) | `layout_hyper.rs` | `hyper` (default), `direct`, `batch`, `naive` | host arena or mapped device slots |
//!
//! Beside them, outside the seam, sit the corpus instruments: the serial
//! `fold`, the `scan` form and the `bake`, each held bit-exact (or at a stated
//! eps tier) to the JS oracle's recorded answers in `engine/fixtures` by the
//! `--fixture-*` instruments. The JS oracle itself (`viz-web/glyph3d-js`) is
//! frozen and not executed here.
//!
//! WHAT IS DELIBERATELY NOT HERE:
//!
//! - **A position in the return value.** `LayoutGlyphs` cannot produce records
//!   at all; a gate that needs them asks [`VerifyLayout`], a separate trait.
//!   That is what lets a device-resident backend keep glyphs on the device.
//!   IT IS NOT THE SAME AS DELETING THE READBACK: `VerifyLayout` gates the
//!   API, not the copy, and a recording run still pays it. What deletes the
//!   copy is the direct path — `HyperLayout::layout_items` writes instances
//!   into the caller's arena and no 32 B wire record exists at all. The
//!   recording path is the verification form. Which strategies exist, and
//!   what each costs, comes from `--repo-scan-only`, not from this comment.
//! - **`text::reference_layout`.** It is a second, independently-derived
//!   realization of the same layout and its whole value is that it shares no
//!   lineage with the fold. It stays where it is.
//! - **The `--repo-engine` strategy names.** `direct`/`batch`/`naive` are CLI
//!   choices (`repo::Strategy`) that select how a load records and reports,
//!   not separate contracts; all three construct the same `HyperLayout`.

pub mod dispatch;
pub use glyph_scene_data::layout_types as types;

pub use dispatch::LayoutEngine;
pub(crate) use types::compact_records_into;
pub use types::{
    diff_backends, BackendOutput, BackendPhases, ByteSpan, EmittedSlots, FileTintAccum, GlyphArena,
    GlyphRecord, InkExtent, ItemParams, ItemPlacement, LayoutError, LayoutGlyphs, LayoutItem,
    PageExtent, Paint, RepoFile, VerifyLayout, VerifyReport, DEFAULT_COLOR_PACKED,
    LAYOUT_BAD_PARAMS, LAYOUT_PAST_BUDGET,
};

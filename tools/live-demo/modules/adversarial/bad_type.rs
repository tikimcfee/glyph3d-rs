use glyph_live_api::{Host, LiveCtx};

// Deliberate E0308 type mismatch: must be refused at load with file:line diagnostic.
pub fn hud(_h: Host<LiveCtx>) {
    let broken: u32 = "not_a_number";
    let _ = broken;
}

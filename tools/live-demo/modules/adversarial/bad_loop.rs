use glyph_live_api::{Host, LiveCtx};

// Deliberate infinite loop: must be terminated deterministically by Budget fuel.
pub fn hud(_h: Host<LiveCtx>) {
    let mut x: u64 = 0;
    loop {
        x = x.wrapping_add(1);
        core::hint::black_box(x);
    }
}

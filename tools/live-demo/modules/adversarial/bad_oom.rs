use glyph_live_api::{Host, LiveCtx};

// Deliberate unbounded heap growth: must be stopped by Budget allocation cap.
pub fn hud(_h: Host<LiveCtx>) {
    let mut slabs: Vec<Vec<u8>> = Vec::new();
    loop {
        slabs.push(vec![0xA5u8; 1024 * 1024]);
        core::hint::black_box(slabs.len());
    }
}

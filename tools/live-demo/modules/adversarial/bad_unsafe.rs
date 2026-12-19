use glyph_live_api::{Host, LiveCtx};

// Deliberate sandbox escape: unsafe & raw pointer deref are denied at load time.
pub fn hud(_h: Host<LiveCtx>) {
    let p: *const u8 = core::ptr::null();
    let _ = unsafe { *p };
}

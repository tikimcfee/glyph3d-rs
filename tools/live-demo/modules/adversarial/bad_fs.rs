use glyph_live_api::{Host, LiveCtx};

// Deliberate sandbox escape: std::fs is denied at load time.
pub fn hud(_h: Host<LiveCtx>) {
    let _ = std::fs::read_to_string("/etc/passwd");
}

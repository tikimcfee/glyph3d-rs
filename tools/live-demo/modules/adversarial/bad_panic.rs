use glyph_live_api::{Host, LiveCtx};

// Deliberate guest panic: must be contained by guard without crashing Stage.
pub fn hud(_h: Host<LiveCtx>) {
    panic!("deliberate adversarial guest panic");
}

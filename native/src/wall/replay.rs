//! Offscreen terminal byte-stream replay (`--wall-replay FILE --screenshot OUT.png`).
//!
//! Feeds a recorded stream of raw terminal bytes (such as a `g3d-termd` subscriber
//! capture containing `REPAINT` + `OUTPUT` frames) through [`glyph_vt::Vt`] at a fixed
//! `(cols, rows)` grid size into the resulting [`term_cells::Screen`]; the CLI driver that
//! renders it (`render_replay_offscreen`) lives with the other offscreen renders in
//! the renderer and is re-exported here.

use glyph_vt::{Theme, Vt};
use term_cells::Screen;

#[cfg(feature = "wgpu")]
pub use super::renderer::render_replay_offscreen;

/// Feed `bytes` through a passive [`Vt`] emulator of `cols` × `rows` cells under the
/// wall's default [`Theme`] and return the resolved [`Screen`].
pub fn replay_screen(bytes: &[u8], cols: u16, rows: u16) -> Screen {
    let theme = Theme::default();
    let mut vt = Vt::new(cols, rows, &theme);
    vt.feed(bytes);
    let mut screen = Screen::new(cols, rows);
    vt.fill(&mut screen);
    screen
}

#[cfg(test)]
mod tests {
    use super::*;
    use term_cells::rgb;

    #[test]
    fn replay_screen_decodes_ansi_colours_and_cursor_position() {
        let stream = b"\x1b[H\x1b[2J\x1b[38;2;120;200;80mhello\x1b[0m world";
        let screen = replay_screen(stream, 80, 24);
        assert_eq!((screen.cols, screen.rows), (80, 24));
        assert_eq!(screen.row(0)[0].content, u32::from(b'h'));
        assert_eq!(screen.row(0)[0].fg, rgb(120, 200, 80));
        assert_eq!(screen.row(0)[6].content, u32::from(b'w'));
        assert_eq!(screen.cursor.col, 11);
        assert_eq!(screen.cursor.row, 0);
    }
}

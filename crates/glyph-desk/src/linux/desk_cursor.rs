//! Whether the desktop's one pointer is hidden, from what each monitor's stream says of it.
//!
//! `KWin` never sends an empty picture for a hidden pointer. It marks the stream as having no
//! cursor, which it also does when the pointer is on another monitor. So the pointer is hidden
//! when no monitor has it, and that is what a viewer is told (a 0x0 `CursorShape`): a game hides
//! the pointer while the mouse turns its camera.
//!
//! A monitor nobody streams can't say it has the pointer. Someone moving it there at the desk
//! looks like hiding it, until the viewer's mouse moves it back.

use glyph_media::PairedControlMsg;

/// What one buffer of a monitor's stream says about the pointer.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum CursorNews {
    /// The pointer is not drawn on this monitor.
    Away,
    /// It is, and looks as it did.
    Here,
    /// It is, and looks like this (a `CursorShape`).
    Shape(PairedControlMsg),
}

/// The pointer across the monitors one capture thread streams.
pub(super) struct DeskCursor {
    /// Whether each monitor has the pointer; `None` until its stream has said.
    here: Vec<Option<bool>>,
    /// The monitor that had the pointer last: the one whose viewer is told when it is hidden.
    last: Option<usize>,
    /// Hash of the shape each monitor's viewer was last sent ([`HIDDEN`] when told it is hidden).
    sent: Vec<Option<u64>>,
    /// How the pointer looks when it is shown.
    shape: Option<PairedControlMsg>,
}

const HIDDEN: u64 = 0;

impl DeskCursor {
    pub(super) fn new(monitors: usize) -> Self {
        Self {
            here: vec![None; monitors],
            last: None,
            sent: vec![None; monitors],
            shape: None,
        }
    }

    /// Take `news` from monitor `idx`: the messages to send, each with its monitor.
    pub(super) fn observe(
        &mut self,
        idx: usize,
        news: CursorNews,
    ) -> Vec<(usize, PairedControlMsg)> {
        self.here[idx] = Some(news != CursorNews::Away);
        if let CursorNews::Shape(shape) = &news {
            self.shape = Some(shape.clone());
        }
        if news == CursorNews::Away {
            return self.hidden_if_nowhere(idx);
        }
        self.last = Some(idx);
        let mut out = Vec::new();
        if let Some(shape) = self.shape.clone() {
            // A monitor told the pointer is hidden hears that it isn't, wherever it is now.
            for i in 0..self.sent.len() {
                if i == idx || self.sent[i] == Some(HIDDEN) {
                    self.tell(i, shape.clone(), &mut out);
                }
            }
        }
        out
    }

    /// Monitor `idx` is no longer streamed and says nothing more: the messages to send.
    pub(super) fn stream_ended(&mut self, idx: usize) -> Vec<(usize, PairedControlMsg)> {
        self.here[idx] = Some(false);
        self.hidden_if_nowhere(idx)
    }

    /// Tell the viewer of the monitor that had the pointer last, or else of `idx`, once no
    /// monitor has it. The streams say so in any order.
    fn hidden_if_nowhere(&mut self, idx: usize) -> Vec<(usize, PairedControlMsg)> {
        let mut out = Vec::new();
        if self.here.iter().all(|h| *h == Some(false)) {
            self.tell(self.last.unwrap_or(idx), hidden_shape(), &mut out);
        }
        out
    }

    fn tell(
        &mut self,
        idx: usize,
        shape: PairedControlMsg,
        out: &mut Vec<(usize, PairedControlMsg)>,
    ) {
        let PairedControlMsg::CursorShape { hash, .. } = &shape else {
            return;
        };
        if self.sent[idx] != Some(*hash) {
            self.sent[idx] = Some(*hash);
            out.push((idx, shape));
        }
    }
}

fn hidden_shape() -> PairedControlMsg {
    PairedControlMsg::CursorShape {
        hash: HIDDEN,
        width: 0,
        height: 0,
        hotspot_x: 0,
        hotspot_y: 0,
        rgba_b64: String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shape(hash: u64) -> PairedControlMsg {
        PairedControlMsg::CursorShape {
            hash,
            width: 8,
            height: 8,
            hotspot_x: 0,
            hotspot_y: 0,
            rgba_b64: "AA==".to_owned(),
        }
    }

    /// The `(monitor, shape hash)` pairs sent for each piece of news in turn.
    fn sent(cursor: &mut DeskCursor, news: Vec<(usize, CursorNews)>) -> Vec<Vec<(usize, u64)>> {
        news.into_iter()
            .map(|(idx, n)| {
                cursor
                    .observe(idx, n)
                    .into_iter()
                    .map(|(i, msg)| match msg {
                        PairedControlMsg::CursorShape { hash, .. } => (i, hash),
                        other => panic!("only shapes are sent, not {other:?}"),
                    })
                    .collect()
            })
            .collect()
    }

    use CursorNews::{Away, Here, Shape};

    #[test]
    fn a_pointer_no_monitor_has_is_hidden_and_comes_back_as_it_looked() {
        let mut cursor = DeskCursor::new(1);
        assert_eq!(
            sent(
                &mut cursor,
                vec![
                    (0, Shape(shape(7))),
                    (0, Here),
                    (0, Away),
                    (0, Away),
                    // KWin sends no picture when the look did not change.
                    (0, Here),
                ]
            ),
            [
                vec![(0, 7)],
                vec![],
                vec![(0, HIDDEN)],
                vec![],
                vec![(0, 7)]
            ]
        );
    }

    #[test]
    fn a_pointer_on_another_monitor_is_not_hidden() {
        let mut cursor = DeskCursor::new(2);
        assert_eq!(
            sent(
                &mut cursor,
                vec![
                    (0, Shape(shape(7))),
                    // The other monitor has not said yet, then has it.
                    (0, Away),
                    (1, Shape(shape(7))),
                    (0, Away),
                ]
            ),
            [vec![(0, 7)], vec![], vec![(1, 7)], vec![]]
        );
    }

    #[test]
    fn a_monitor_told_hidden_hears_when_the_pointer_shows_on_another() {
        let mut cursor = DeskCursor::new(2);
        assert_eq!(
            sent(
                &mut cursor,
                vec![
                    (1, Away),
                    (0, Shape(shape(7))),
                    (0, Away),
                    (1, Shape(shape(9))),
                ]
            ),
            [
                vec![],
                vec![(0, 7)],
                vec![(0, HIDDEN)],
                vec![(0, 9), (1, 9)]
            ]
        );
    }

    #[test]
    fn a_monitor_no_longer_streamed_does_not_keep_the_pointer_shown() {
        let mut cursor = DeskCursor::new(2);
        let _ = sent(&mut cursor, vec![(1, Here), (0, Shape(shape(7)))]);
        assert_eq!(sent(&mut cursor, vec![(0, Away)]), [vec![]]);
        let told = cursor.stream_ended(1);
        assert_eq!(told, [(0, hidden_shape())]);
    }

    #[test]
    fn the_monitor_the_pointer_was_hidden_on_is_told_whichever_stream_says_so_last() {
        let mut cursor = DeskCursor::new(2);
        assert_eq!(
            sent(
                &mut cursor,
                vec![
                    (0, Shape(shape(7))),
                    // It crosses to the other monitor and is hidden there, and only then does
                    // the first say it left.
                    (1, Shape(shape(7))),
                    (1, Away),
                    (0, Away),
                ]
            ),
            [vec![(0, 7)], vec![(1, 7)], vec![], vec![(1, HIDDEN)]]
        );
    }
}

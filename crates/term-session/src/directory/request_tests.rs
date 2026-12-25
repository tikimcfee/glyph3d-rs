use std::sync::{mpsc, Arc, Mutex};

use termd_client::Capture;

use super::*;

/// A capture of a group nobody watches fails at once and leaves nothing watched.
#[test]
fn a_capture_never_watches() {
    let (tx, wakes) = mpsc::channel();
    let tx = Mutex::new(tx);
    let dir = TerminalDirectory::new(
        HubOptions::default(),
        Arc::new(move || {
            let _ = tx.lock().unwrap().send(());
        }),
    );
    let t = Target::Socket("/nonexistent/g3d-capture.sock".into());
    let ticket = dir.capture(
        &t,
        Capture {
            id: "c1".into(),
            format: None,
            history_rows: None,
            unwrap: None,
        },
    );
    let result = loop {
        if let Some(c) = dir.take_captured().into_iter().find(|c| c.ticket == ticket) {
            break c.result;
        }
        wakes.recv().expect("directory gone waiting for a capture");
    };
    assert!(result.is_err());
    assert!(dir.snapshot().namespaces.is_empty());
    assert!(dir.shared.lock().places.is_empty());
}

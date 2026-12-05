//! The event loop's user event (`Wake`), which the terminals' reader threads, the
//! control socket and the perf probe send to wake the window.

/// What a reader thread sends the event loop: something arrived, look.
#[derive(Clone, Copy, Debug)]
pub struct Wake;

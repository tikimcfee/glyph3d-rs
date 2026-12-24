//! Built-in designer spring motion tokens.

use crate::spring::{Spring, Token};

/// Pointer-tied: takes the edge off a jump without lagging the hand.
pub const INSTANT: Token = Token {
    enter: Spring::new(0.10, 0.0),
    exit: Spring::new(0.10, 0.0),
};

/// Small controls answering a click: indicators, leading widths, exits.
pub const SNAP: Token = Token {
    enter: Spring::new(0.25, 0.0),
    exit: Spring::new(0.20, 0.0),
};

/// Default state change: arrives and stops, zero drama.
pub const SETTLE: Token = Token {
    enter: Spring::new(0.30, 0.0),
    exit: Spring::new(0.24, 0.0),
};

/// Layout moving out of the way: siblings sliding into a gap, containers resizing.
pub const REFLOW: Token = Token {
    enter: Spring::new(0.40, 0.0),
    exit: Spring::new(0.32, 0.0),
};

/// Big surfaces travelling: drawers, sheets, window slabs.
pub const GLIDE: Token = Token {
    enter: Spring::new(0.28, 0.0),
    exit: Spring::new(0.23, 0.0),
};

/// One shape becoming another: chip opening into its panel, menu out of its button.
pub const MORPH: Token = Token {
    enter: Spring::new(0.30, 0.16),
    exit: Spring::new(0.27, 0.08),
};

/// Release with a little life in it: presses and confirmations.
pub const POP: Token = Token {
    enter: Spring::new(0.25, 0.15),
    exit: Spring::new(0.20, 0.05),
};

/// Slow reveals and wipes the eye should follow (not utility UI).
pub const DRIFT: Token = Token {
    enter: Spring::new(0.85, 0.0),
    exit: Spring::new(0.60, 0.0),
};

/// Small surfaces and parts answering a click: dialog scale, switch thumb.
pub const SWIFT: Token = Token {
    enter: Spring::new(0.20, 0.0),
    exit: Spring::new(0.15, 0.0),
};

/// Leading edge of a selection indicator stretching to a new choice.
pub const LEAD: Token = Token {
    enter: Spring::new(0.15, 0.0),
    exit: Spring::new(0.15, 0.0),
};

/// Trailing edge of a selection indicator catching up to a new choice.
pub const TRAIL: Token = Token {
    enter: Spring::new(0.22, 0.0),
    exit: Spring::new(0.22, 0.0),
};

/// Cinematic camera move; interactive pan or zoom uses [`GLIDE`].
pub const CAMERA: Token = Token {
    enter: Spring::new(1.20, 0.0),
    exit: Spring::new(1.20, 0.0),
};

//! The wall's UI described as plain data, so any backend can draw it.
//!
//! A view here says *what* is on screen (a list of sections and rows, a detail page, the
//! activity bar, the status bar) and *what each click asks for* (an [`Intent`]: a wall verb
//! line). It says nothing about pixels, widgets or events: a backend (egui today; Makepad or
//! gpui later) draws each primitive in the [`Theme`]'s tokens and reports the intents a person
//! triggers. The wall builds views from its state (`wall_core::views`), so every backend shows
//! the same thing and none of them holds state of its own.
//!
//! Dependencies: serde alone. No backend, no wall types.

mod gallery;
mod theme;
mod view;

pub use gallery::gallery;
pub use theme::{Borders, Fonts, Radii, Rgba, Sizes, Spacing, Surfaces, Texts, Theme, Tones};
pub use view::*;

//! The terminal wall's egui layer, lifted out of `native/src/wall/`: [`ui`] (the on-demand egui
//! host [`ui::WallUi`], the `F1` debug HUD and the composite pass onto the wall's surface),
//! [`panels`] (the topbar, bar buttons, palette, sidebar, docked panels, menus, Agent View
//! cards, resize grips and cards) and [`mount`] (the panels mounted on a wall and their verbs).
//! Depends on no shell (`app`, `window`, `script`, keys, sessions) and no engine.

pub mod kit;
pub mod minimap;
pub mod mount;
pub mod panels;
#[cfg(test)]
pub(crate) mod test_support;
pub mod ui;

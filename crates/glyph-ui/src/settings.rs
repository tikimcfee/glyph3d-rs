//! Native floating two-pane Stage Settings window builder (zero `egui`).
//!
//! Renders a draggable, closable floating window inside Stage's HUD pass with left-hand category
//! tabs (`Keybindings`, `Colors & Theme`, `Fonts & Text`, `Layout & 3D`, `Behavior & Dock`), a
//! GPU-clipped pixel-scrolled right-hand content pane with logical inline subsections, live
//! held-keys recording banner, typed property controls, slim rounded scrollbar, and footer bar.

mod layout;
mod model;
mod painter;
mod properties;
mod rows;
mod shell;

#[cfg(test)]
mod tests;

pub use layout::settings_list_metrics;
pub use model::{
    SettingsColorPickerModel, SettingsKeybindRow, SettingsListMetrics, SettingsModel,
    SettingsPaneContent, SettingsPropertyRow, SettingsPropertyValue, SettingsRecorderModel,
    SettingsSearchItem, SettingsSearchModel, SettingsStatusTone, SettingsTabItem,
    SETTINGS_DEFAULT_SIZE,
};
pub use rows::super_pill_label;
pub use shell::build_settings;

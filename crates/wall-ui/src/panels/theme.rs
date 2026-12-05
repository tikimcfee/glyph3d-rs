//! Panel colours that more than one panel defined under the same name with the same value. A
//! colour that only one panel uses, or that two panels name differently or give a different
//! value, stays with its panel.

/// A panel's or popup's 1 px border (context menu, help panel).
pub(crate) const BORDER_COLOR: egui::Color32 = egui::Color32::from_rgb(0x2a, 0x30, 0x3c);
/// A toggled-on button's or chip's fill (docked panels, help panel).
pub(crate) const BTN_ON_BG: egui::Color32 = egui::Color32::from_rgb(0x1d, 0x23, 0x30);
/// A text field's fill (docked panels, context menu, help panel).
pub(crate) const FIELD_BG: egui::Color32 = egui::Color32::from_rgb(0x0b, 0x0d, 0x13);

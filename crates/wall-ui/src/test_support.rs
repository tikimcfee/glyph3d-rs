//! Headless egui helpers the panel tests share (each was copied, identically, into more than one
//! panel's tests): a wall-configured context, a headless pass that takes the root context, and the
//! texts a pass painted. Helpers that drive one panel's `show` stay with that panel's tests.

use crate::ui::configure_wall_context;

/// A fresh egui context configured as the wall configures its own (fonts, style).
pub(crate) fn make_ctx() -> egui::Context {
    let ctx = egui::Context::default();
    configure_wall_context(&ctx, &glyph_config::settings().wall);
    ctx
}

/// One headless pass over `raw`, `build` drawing into the root context.
pub(crate) fn run_headless(
    ctx: &egui::Context,
    raw: egui::RawInput,
    mut build: impl FnMut(&egui::Context),
) -> egui::FullOutput {
    let mut full = ctx.run_ui(raw, |ui| build(ui.ctx()));
    // Headless unit tests do not upload font textures to a GPU backend;
    // clear epaint's debug-assertion delta tracker before returning.
    full.textures_delta.clear();
    full
}

/// Every text a pass painted, in paint order, nested shape lists included.
pub(crate) fn collect_shape_texts(shapes: &[egui::epaint::ClippedShape]) -> Vec<String> {
    let mut out = Vec::new();
    fn walk(shape: &egui::epaint::Shape, out: &mut Vec<String>) {
        match shape {
            egui::epaint::Shape::Text(t) => out.push(t.galley.text().to_string()),
            egui::epaint::Shape::Vec(v) => {
                for s in v {
                    walk(s, out);
                }
            }
            _ => {}
        }
    }
    for cs in shapes {
        walk(&cs.shape, &mut out);
    }
    out
}

/// Every text a pass painted with the font family of its first section, in paint order.
pub(crate) fn collect_shape_fonts(
    shapes: &[egui::epaint::ClippedShape],
) -> Vec<(String, egui::FontFamily)> {
    let mut out = Vec::new();
    fn walk(shape: &egui::epaint::Shape, out: &mut Vec<(String, egui::FontFamily)>) {
        match shape {
            egui::epaint::Shape::Text(t) => {
                if let Some(section) = t.galley.job.sections.first() {
                    out.push((
                        t.galley.text().to_string(),
                        section.format.font_id.family.clone(),
                    ));
                }
            }
            egui::epaint::Shape::Vec(v) => {
                for s in v {
                    walk(s, out);
                }
            }
            _ => {}
        }
    }
    for cs in shapes {
        walk(&cs.shape, &mut out);
    }
    out
}

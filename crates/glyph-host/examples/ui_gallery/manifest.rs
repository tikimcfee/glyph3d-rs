//! `ui_gallery`'s bookkeeping, apart from its drawing: what a picture is called, how large one
//! may be, and what the manifest says after a run, a run that drew nothing, and a run that
//! failed half way. No device and no file but the manifest's own, so
//! `crates/glyph-host/src/examples_tests.rs` holds it without a GPU.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{json, Value};

/// The viewport a run draws when `--size` is not given.
pub const DEFAULT_SIZE: (u32, u32) = (1440, 900);
/// The most bytes of RGBA one picture may be without `--allow-large-pictures`: enough for a
/// 3840x2160 viewport at 2x (about 127 MiB), far under the gibibyte the largest viewport at 2x
/// would take, on a GPU that other work shares.
pub const MAX_PICTURE_BYTES: u64 = 128 * 1024 * 1024;

/// What tells one look of a scene from another, beyond its theme and scale.
#[derive(Clone, Debug, PartialEq)]
pub struct Variant<'a> {
    pub size: (u32, u32),
    /// The font family, when it is not the default one.
    pub family: Option<&'a str>,
    /// The font weight, when it is not the default one.
    pub weight: Option<f32>,
    /// `--font-px`, when given.
    pub font_px: Option<f32>,
    pub label: Option<&'a str>,
}

/// `<scene>__<theme>__<scale>x[__<W>x<H>][__<family>][__w<weight>][__<px>px][__<label>]`: an
/// entry's name in the manifest and its file's stem. The parts in brackets are there when the
/// run differs from the defaults in them, so a run at another size or font writes pictures and
/// entries of its own beside the earlier ones instead of over them.
pub fn entry_name(scene: &str, theme: &str, scale: u32, variant: &Variant<'_>) -> String {
    let mut name = format!("{scene}__{theme}__{scale}x");
    if variant.size != DEFAULT_SIZE {
        name.push_str(&format!("__{}x{}", variant.size.0, variant.size.1));
    }
    if let Some(family) = variant.family {
        name.push_str(&format!("__{family}"));
    }
    if let Some(weight) = variant.weight {
        name.push_str(&format!("__w{weight}"));
    }
    if let Some(px) = variant.font_px {
        name.push_str(&format!("__{px}px"));
    }
    if let Some(label) = variant.label {
        name.push_str(&format!("__{label}"));
    }
    name
}

/// The bytes of RGBA a picture of `size` logical pixels at `scale` is.
pub fn picture_bytes(size: (u32, u32), scale: u32) -> u64 {
    u64::from(size.0) * u64::from(scale) * u64::from(size.1) * u64::from(scale) * 4
}

/// Refuses a picture over [`MAX_PICTURE_BYTES`] unless `allow_large` says it is meant.
pub fn check_picture_size(size: (u32, u32), scale: u32, allow_large: bool) -> Result<(), String> {
    let bytes = picture_bytes(size, scale);
    if bytes > MAX_PICTURE_BYTES && !allow_large {
        return Err(format!(
            "a {}x{} picture at {scale}x is {} MiB of pixels, over the {} MiB a run takes \
             unasked: pass --allow-large-pictures if it is meant",
            size.0,
            size.1,
            bytes / (1024 * 1024),
            MAX_PICTURE_BYTES / (1024 * 1024)
        ));
    }
    Ok(())
}

/// What became of an entry a run offered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Recorded {
    /// It is the manifest's entry of that name now.
    Written,
    /// The run drew no picture and the manifest has one of that name: its entry stays.
    KeptPictured,
}

/// A manifest in memory: its entries by name, and its runs.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Manifest {
    pub entries: BTreeMap<String, Value>,
    pub runs: Vec<Value>,
}

impl Manifest {
    /// The manifest in `text`, or `None` when it is not one this tool wrote.
    pub fn parse(text: &str) -> Option<Self> {
        let Ok(Value::Object(mut manifest)) = serde_json::from_str::<Value>(text) else {
            return None;
        };
        let mut list = |key: &str| match manifest.remove(key) {
            Some(Value::Array(items)) => items,
            _ => Vec::new(),
        };
        let entries = list("entries")
            .into_iter()
            .filter_map(|e| Some((e.get("name")?.as_str()?.to_owned(), e)))
            .collect();
        Some(Self {
            entries,
            runs: list("runs"),
        })
    }

    /// The manifest at `path`; an empty one when there is none, and when the file is not a
    /// manifest (said on stderr: the run will replace it).
    pub fn read(path: &Path) -> Self {
        let Ok(text) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        Self::parse(&text).unwrap_or_else(|| {
            eprintln!(
                "ui_gallery: {} is not a manifest; starting a new one",
                path.display()
            );
            Self::default()
        })
    }

    /// Whether the entry `name` has a picture.
    pub fn has_picture(&self, name: &str) -> bool {
        self.entries
            .get(name)
            .is_some_and(|e| e.get("file").is_some_and(Value::is_string))
    }

    /// Offers `entry` for `name`. An entry with a picture replaces whatever was there, since
    /// its files just did. An entry without one (`--no-render`) never replaces an entry with a
    /// picture: that picture is still on disk and its entry still describes it.
    pub fn record(&mut self, name: &str, entry: Value, rendered: bool) -> Recorded {
        if !rendered && self.has_picture(name) {
            return Recorded::KeptPictured;
        }
        self.entries.insert(name.to_owned(), entry);
        Recorded::Written
    }

    /// A picture of `name` could not be finished after its files were begun: whatever the
    /// manifest said of them is no longer known to be true, so the entry says only that.
    pub fn forget_picture(&mut self, name: &str, error: &str) {
        self.entries.insert(
            name.to_owned(),
            json!({
                "name": name,
                "file": null,
                "crop_file": null,
                "rendered": false,
                "error": error,
            }),
        );
    }

    /// The manifest as it is written: `head`'s fields (the last run's revision and adapter),
    /// every run, every entry in name order.
    pub fn to_value(&self, head: &Value) -> Value {
        let mut manifest = json!({ "tool": "ui_gallery", "version": 1 });
        if let (Some(out), Some(head)) = (manifest.as_object_mut(), head.as_object()) {
            for (key, value) in head {
                out.insert(key.clone(), value.clone());
            }
            out.insert("runs".to_owned(), Value::Array(self.runs.clone()));
            out.insert(
                "entries".to_owned(),
                Value::Array(self.entries.values().cloned().collect()),
            );
        }
        manifest
    }
}

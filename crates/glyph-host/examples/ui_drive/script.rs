//! What a `ui_drive` script says: steps of synthetic input, waits, expectations on what is on
//! screen, and named screenshots. Plain data and its checks; the example runs it, and
//! `crates/glyph-host/src/app/input/tests_inject.rs` includes this file, holds its checks and
//! replays the shipped scripts of `tools/ui-drive/` against a headless Stage.

use std::collections::BTreeSet;

use glyph_port::InputEvent;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// How long an expectation or a stillness wait gets when a step does not say.
pub const DEFAULT_TIMEOUT_MS: u64 = 5_000;
/// The longest a step may ask to wait.
pub const MAX_TIMEOUT_MS: u64 = 60_000;

const fn default_timeout_ms() -> u64 {
    DEFAULT_TIMEOUT_MS
}

/// One scripted run against a private Stage.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Script {
    /// A short name: letters, digits, `-` and `_`. Reports and default output directories use it.
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// Start a fixture fleet (a fake bus with one local host, a few agents and a roster) and
    /// point Stage at it, so the dock offers what it offers with a fleet. Off, Stage runs with
    /// `GLYPH_NO_FLEET=1`.
    #[serde(default)]
    pub fleet: bool,
    /// Keep the shell Stage opens in its first window. Off, the run waits for it and stops it
    /// before the first step, and fails without sending anything if it does not see it appear
    /// and go: `g3d-termd` starts it as the user's own login shell, in the user's own home, and
    /// a key or text the script sends while no modal has the keyboard is typed into it. A
    /// script that wants a terminal on screen can open a harmless one with a `control` step
    /// (`{"type": "spawn_terminal", "command": ["cat"]}`).
    #[serde(default)]
    pub keep_boot_terminal: bool,
    /// Values merged over the private `stage.json` the run starts with.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub config: Value,
    pub steps: Vec<Step>,
}

/// One step. Exactly one of the forms, tagged by its one key.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Step {
    /// One synthetic input event, as `ControlCommand::Input` takes it.
    Input(InputEvent),
    /// Any other control command as its wire JSON (`{"type": "spawn_terminal", ...}`): set-up
    /// a hand would do outside the UI under test. Not for what the script is testing.
    Control(Value),
    /// Wait until two looks at Stage a moment apart find the same elements, pointer, windows
    /// and poses.
    WaitStill(WaitStill),
    /// Wait until every condition holds, or fail when the time is up.
    Expect(Expect),
    /// A screenshot named `name`, written as `<out>/<name>.png` once two captures in a row are
    /// the same picture.
    Shot(Shot),
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WaitStill {
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
}

/// A screenshot step.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Shot {
    pub name: String,
    /// The picture must differ from this earlier shot: what the steps between did shows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub differs_from: Option<String>,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
}

/// Conditions on the element table (`stagectl elements`) and the tree (`stagectl tree`). All
/// that are given must hold at once.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Expect {
    /// Element ids that must be in the table.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub elements: Vec<String>,
    /// Element ids that must not be.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub no_elements: Vec<String>,
    /// Layers (`palette`, `spawn_modal`, `dock`, ...) that must be drawn.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub layers: Vec<String>,
    /// Layers that must not be.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub no_layers: Vec<String>,
    /// Labels that must read as given.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<LabelExpect>,
    /// Fields of a layer's entry in the tree that must equal a value.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub layer_fields: Vec<LayerFieldExpect>,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
}

/// Some element's label contains `contains`: the element `id`, or any element of `layer`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LabelExpect {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layer: Option<String>,
    pub contains: String,
}

/// The tree's entry for the layer `layer` has `field` equal to `equals`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LayerFieldExpect {
    pub layer: String,
    pub field: String,
    pub equals: Value,
}

fn is_plain_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn check_timeout(what: &str, ms: u64) -> Result<(), String> {
    if ms == 0 || ms > MAX_TIMEOUT_MS {
        return Err(format!(
            "{what}: timeout_ms must be 1 to {MAX_TIMEOUT_MS} (got {ms})"
        ));
    }
    Ok(())
}

impl Expect {
    /// Whether the step asks for anything.
    pub fn is_empty(&self) -> bool {
        self.elements.is_empty()
            && self.no_elements.is_empty()
            && self.layers.is_empty()
            && self.no_layers.is_empty()
            && self.labels.is_empty()
            && self.layer_fields.is_empty()
    }

    /// What does not hold in `elements` (the `ListElements` reply) and `tree` (the
    /// `SurfaceTree` reply): one line per failed condition, none when all hold.
    pub fn unmet(&self, elements: &Value, tree: &Value) -> Vec<String> {
        let empty = Vec::new();
        let table = elements["elements"].as_array().unwrap_or(&empty);
        let layers = elements["layers"].as_array().unwrap_or(&empty);
        let has_element = |id: &str| table.iter().any(|e| e["id"] == id);
        let has_layer = |name: &str| layers.iter().any(|l| l["layer"] == name);
        let mut unmet = Vec::new();
        for id in &self.elements {
            if !has_element(id) {
                unmet.push(format!("no element '{id}'"));
            }
        }
        for id in &self.no_elements {
            if has_element(id) {
                unmet.push(format!("element '{id}' is there"));
            }
        }
        for name in &self.layers {
            if !has_layer(name) {
                unmet.push(format!("no layer '{name}'"));
            }
        }
        for name in &self.no_layers {
            if has_layer(name) {
                unmet.push(format!("layer '{name}' is there"));
            }
        }
        for want in &self.labels {
            let mut seen: Vec<&str> = Vec::new();
            let found = table
                .iter()
                .filter(|e| want.id.as_ref().is_none_or(|id| e["id"] == id.as_str()))
                .filter(|e| want.layer.as_ref().is_none_or(|l| e["layer"] == l.as_str()))
                .filter_map(|e| e["label"].as_str())
                .any(|label| {
                    seen.push(label);
                    label.contains(&want.contains)
                });
            if !found {
                let which = match (&want.id, &want.layer) {
                    (Some(id), _) => format!("element '{id}'"),
                    (None, Some(layer)) => format!("layer '{layer}'"),
                    (None, None) => "any element".to_owned(),
                };
                seen.truncate(6);
                unmet.push(format!(
                    "no label of {which} contains {:?} (labels there: {seen:?})",
                    want.contains
                ));
            }
        }
        for want in &self.layer_fields {
            let entries: Vec<&Value> = tree["outputs"]
                .as_array()
                .unwrap_or(&empty)
                .iter()
                .flat_map(|o| o["hud_layers"].as_array().unwrap_or(&empty))
                .filter(|l| l["kind"] == want.layer.as_str())
                .collect();
            if !entries.iter().any(|l| l[&want.field] == want.equals) {
                let got: Vec<&Value> = entries.iter().map(|l| &l[&want.field]).collect();
                unmet.push(format!(
                    "layer '{}' has no {} == {} (got {got:?})",
                    want.layer, want.field, want.equals
                ));
            }
        }
        unmet
    }
}

impl Script {
    /// Parse a script and check it: a script that cannot run is refused before Stage starts.
    pub fn parse(text: &str) -> Result<Self, String> {
        let script: Self = serde_json::from_str(text).map_err(|e| format!("not a script: {e}"))?;
        script.check()?;
        Ok(script)
    }

    /// The names of the script's shots, in order.
    pub fn shot_names(&self) -> Vec<&str> {
        self.steps
            .iter()
            .filter_map(|s| match s {
                Step::Shot(shot) => Some(shot.name.as_str()),
                _ => None,
            })
            .collect()
    }

    /// Whether every step can run: valid input events, plain unique shot names, references to
    /// earlier shots only, expectations that ask for something, sane timeouts.
    pub fn check(&self) -> Result<(), String> {
        if !is_plain_name(&self.name) {
            return Err(format!(
                "script name '{}' must be 1 to 64 letters, digits, '-' or '_'",
                self.name
            ));
        }
        if !(self.config.is_null() || self.config.is_object()) {
            return Err("config must be an object".to_owned());
        }
        if self.steps.is_empty() {
            return Err("a script needs at least one step".to_owned());
        }
        let mut shots: BTreeSet<&str> = BTreeSet::new();
        for (idx, step) in self.steps.iter().enumerate() {
            let at = |e: String| format!("step {}: {e}", idx + 1);
            match step {
                Step::Input(event) => event.validate().map_err(at)?,
                Step::Control(command) => {
                    let ty = command["type"].as_str().unwrap_or_default();
                    if ty.is_empty() {
                        return Err(at("control needs a command with a \"type\"".to_owned()));
                    }
                    if ty == "input" || ty == "capture_output" || ty == "subscribe_events" {
                        return Err(at(format!(
                            "control '{ty}': use the step made for it (input, shot)"
                        )));
                    }
                }
                Step::WaitStill(wait) => {
                    check_timeout("wait_still", wait.timeout_ms).map_err(at)?
                }
                Step::Expect(expect) => {
                    if expect.is_empty() {
                        return Err(at("expect asks for nothing".to_owned()));
                    }
                    for label in &expect.labels {
                        if label.contains.is_empty() {
                            return Err(at("expect label: contains must not be empty".to_owned()));
                        }
                    }
                    check_timeout("expect", expect.timeout_ms).map_err(at)?;
                }
                Step::Shot(shot) => {
                    if !is_plain_name(&shot.name) {
                        return Err(at(format!(
                            "shot name '{}' must be 1 to 64 letters, digits, '-' or '_'",
                            shot.name
                        )));
                    }
                    if let Some(before) = &shot.differs_from {
                        if !shots.contains(before.as_str()) {
                            return Err(at(format!(
                                "shot '{}' differs_from '{before}', which is not an earlier shot",
                                shot.name
                            )));
                        }
                    }
                    if !shots.insert(shot.name.as_str()) {
                        return Err(at(format!("shot name '{}' is used twice", shot.name)));
                    }
                    check_timeout("shot", shot.timeout_ms).map_err(at)?;
                }
            }
        }
        Ok(())
    }
}

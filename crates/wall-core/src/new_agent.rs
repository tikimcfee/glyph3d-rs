//! Starting an agent from the wall (`wall.agent.new`, `wall.agent.form`, t118): the form a
//! person fills in the context menu, the request it makes, and where the agent's terminal lands.
//!
//! rmuxai is the one authority for starting an agent and for which harnesses and models a host
//! can run: the wall sends its request as the bus's `spawn` op and reads the hosts' rosters from
//! the bus's roster slice ([`RosterHost`], projected by `wall-agents`). What the wall owns is the
//! form's draft and where the new terminal lands. Every row of the form dispatches a
//! `wall.agent.form` verb, so a host that only draws (egui here, Makepad later) holds no state.
//!
//! The folder a form starts in: the right-clicked terminal's own (its shell's working directory,
//! or the agent's), else the configured `agentDir`, else the folder last used on that host, else
//! the host's home (an empty folder, which rmuxai reads as home).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::geom::Point;
use crate::menu::{ChoiceOption, MenuItem};

/// One harness/model pairing a host's roster offers (`agent roster list`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RosterModel {
    pub harness: String,
    pub model: String,
    /// The reasoning effort the entry runs at (`""` for the harness's own default).
    pub effort: String,
    /// Whether the roster offers it now (`false`: disabled, or over a usage limit).
    pub available: bool,
    /// Why it isn't available, when it isn't.
    pub unavailable: String,
}

/// What a host spawns a harness with when the request names no model or effort
/// (`spawn.models.<harness>`, `spawn.effort` in its config).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SpawnDefault {
    pub model: String,
    pub effort: String,
}

/// The harness and model `agent roster pick` recommends on a host.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RosterPick {
    pub harness: String,
    /// `""`: the harness's default.
    pub model: String,
}

/// One host's roster, as the bus's roster slice carries it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RosterHost {
    pub host: String,
    /// Whether the bus reaches the host now.
    pub reachable: bool,
    /// The harnesses the host can run (`claude`, `agy`, `aider`, `shell`).
    pub harnesses: Vec<String>,
    pub models: Vec<RosterModel>,
    /// Per harness, what an unnamed model or effort becomes.
    pub defaults: BTreeMap<String, SpawnDefault>,
    /// Per harness, the next free agent name on the host (rmuxai's naming rule).
    pub suggested_names: BTreeMap<String, String>,
    /// What a new agent on the host starts as, unless the person picks otherwise.
    pub recommended: Option<RosterPick>,
}

/// Where a new agent's terminal lands.
#[derive(Clone, Debug, PartialEq)]
pub enum AgentPlace {
    /// Its window's top-left corner at this world point (the canvas menu's point).
    At(Point),
    /// Beside this terminal, on its right (a terminal's menu).
    Beside(String),
    /// Wherever the wall puts a terminal that arrives (a script naming no place).
    Anywhere,
}

/// A request to start an agent: what `wall.agent.new` takes and the form's start makes.
#[derive(Clone, Debug, PartialEq)]
pub struct NewAgentRequest {
    pub name: String,
    /// The host to start it on (`""`: the wall's own).
    pub host: String,
    pub harness: String,
    /// `""`: the host's default for the harness.
    pub model: String,
    /// `""`: the host's default.
    pub effort: String,
    /// `""`: home on that host.
    pub dir: String,
    /// A fleet task to link it to.
    pub task: String,
    /// Its first message.
    pub message: String,
    pub place: AgentPlace,
}

/// The fields of a [`NewAgentRequest`] a `wall.agent.new` line names as `key=value`.
const REQUEST_KEYS: [&str; 7] = ["host", "harness", "model", "effort", "dir", "task", "at"];

impl NewAgentRequest {
    /// Parse `wall.agent.new`'s arguments:
    /// `<name> harness=<h> [host=H] [model=M] [effort=E] [dir=D] [task=T] [at=X,Y | beside=ID] [-- message…]`.
    pub fn parse(args: &[String]) -> Result<Self, String> {
        let (head, message) = match args.iter().position(|a| a == "--") {
            Some(i) => (&args[..i], args[i + 1..].join(" ")),
            None => (args, String::new()),
        };
        let Some((name, rest)) = head.split_first() else {
            return Err("name the agent: wall.agent.new <name> harness=<claude|agy|…>".into());
        };
        let mut req = Self {
            name: name.clone(),
            host: String::new(),
            harness: String::new(),
            model: String::new(),
            effort: String::new(),
            dir: String::new(),
            task: String::new(),
            message,
            place: AgentPlace::Anywhere,
        };
        for arg in rest {
            let Some((key, value)) = arg.split_once('=') else {
                return Err(format!("'{arg}' isn't key=value"));
            };
            match key {
                "host" => req.host = value.to_owned(),
                "harness" | "backend" => req.harness = value.to_owned(),
                "model" => req.model = value.to_owned(),
                "effort" => req.effort = value.to_owned(),
                "dir" => req.dir = value.to_owned(),
                "task" => req.task = value.to_owned(),
                "at" => {
                    let parsed = value.split_once(',').and_then(|(x, y)| {
                        Some(Point::new(x.trim().parse().ok()?, y.trim().parse().ok()?))
                    });
                    match parsed {
                        Some(p) if p.x.is_finite() && p.y.is_finite() => {
                            req.place = AgentPlace::At(p);
                        }
                        _ => return Err(format!("at takes x,y in world units, not '{value}'")),
                    }
                }
                "beside" => req.place = AgentPlace::Beside(value.to_owned()),
                other => {
                    return Err(format!(
                        "wall.agent.new takes {} or beside=, not '{other}='",
                        REQUEST_KEYS.join("=, ")
                    ));
                }
            }
        }
        req.check()?;
        Ok(req)
    }

    /// The checks the wall can make before it asks (rmuxai makes the rest and says why).
    pub fn check(&self) -> Result<(), String> {
        if self.name == "send" {
            return Err("'send' is reserved: pick another name".into());
        }
        if !crate::conn::is_valid_remote_agent_name(&self.name) {
            return Err(format!(
                "'{}' can't name an agent: letters, digits, - and _, starting with a letter or digit",
                self.name
            ));
        }
        if self.harness.is_empty() {
            return Err("pick a harness (harness=claude, agy, …)".into());
        }
        if !self.host.is_empty()
            && (!crate::conn::is_valid_bus_host(&self.host)
                || ["all", "tasks"]
                    .iter()
                    .any(|r| self.host.eq_ignore_ascii_case(r)))
        {
            return Err(format!("'{}' isn't a host name", self.host));
        }
        if !self.task.is_empty() && !is_task_id(&self.task) {
            return Err(format!(
                "a task id reads <host>-t<n> (hub-t12), not '{}'",
                self.task
            ));
        }
        if self.dir.contains('\0') || self.message.contains('\0') {
            return Err("a folder or message can't hold a NUL".into());
        }
        if !(self.dir.is_empty()
            || self.dir.starts_with('/')
            || self.dir == "~"
            || self.dir.starts_with("~/"))
        {
            return Err(format!(
                "a folder is a whole path (/… or ~/…), not '{}'",
                self.dir
            ));
        }
        if self.harness == "shell" && !self.message.is_empty() {
            return Err("a shell takes no first message".into());
        }
        if self.dir.contains('\n') || self.task.contains(char::is_whitespace) {
            return Err("a folder is one line, and a task id has no spaces".into());
        }
        Ok(())
    }

    /// The `wall.agent.new` line that asks for this request.
    pub fn to_verb(&self) -> Vec<String> {
        let mut parts = vec![
            "wall.agent.new".to_owned(),
            self.name.clone(),
            format!("harness={}", self.harness),
        ];
        for (key, value) in [
            ("host", &self.host),
            ("model", &self.model),
            ("effort", &self.effort),
            ("dir", &self.dir),
            ("task", &self.task),
        ] {
            if !value.is_empty() {
                parts.push(format!("{key}={value}"));
            }
        }
        match &self.place {
            AgentPlace::At(p) => parts.push(format!("at={},{}", p.x, p.y)),
            AgentPlace::Beside(id) => parts.push(format!("beside={id}")),
            AgentPlace::Anywhere => {}
        }
        if !self.message.is_empty() {
            parts.push("--".to_owned());
            parts.push(self.message.clone());
        }
        parts
    }
}

/// Whether `id` reads as rmuxai's task ids do: `<host>-t<n>`, `n` a positive number.
fn is_task_id(id: &str) -> bool {
    id.rsplit_once("-t").is_some_and(|(prefix, n)| {
        crate::conn::is_valid_bus_host(prefix)
            && !n.starts_with('0')
            && !n.is_empty()
            && n.bytes().all(|b| b.is_ascii_digit())
            && n.parse::<u64>().is_ok_and(|v| v > 0)
    })
}

/// The terminal id an agent named `name` on `host` gets on this wall: `gx-<name>` for one on
/// the wall's own host (`own_host`, or `host` empty), `<host>/agents/agent-<name>` otherwise.
pub fn agent_terminal_id(name: &str, host: &str, own_host: &str) -> Option<String> {
    if host.is_empty() || host.eq_ignore_ascii_case(own_host) {
        Some(crate::sidebar::agent_screen_id(name))
    } else {
        crate::conn::remote_agent_terminal_id(host, name)
    }
}

/// A field of the form, as `wall.agent.form set <field> <value>` names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FormField {
    Name,
    Host,
    Harness,
    Model,
    Dir,
    Task,
    Message,
}

impl FormField {
    pub fn parse(word: &str) -> Option<Self> {
        Some(match word {
            "name" => Self::Name,
            "host" => Self::Host,
            "harness" => Self::Harness,
            "model" => Self::Model,
            "dir" | "folder" => Self::Dir,
            "task" => Self::Task,
            "message" => Self::Message,
            _ => return None,
        })
    }

    pub const fn word(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Host => "host",
            Self::Harness => "harness",
            Self::Model => "model",
            Self::Dir => "dir",
            Self::Task => "task",
            Self::Message => "message",
        }
    }
}

/// What the wall knows when a form opens, to fill in its defaults.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FormSeed {
    /// The wall's own host.
    pub own_host: String,
    /// The host of the terminal the form was opened from, when it shows another host's agent.
    pub terminal_host: Option<String>,
    /// That terminal's folder (its shell's working directory, or its agent's).
    pub terminal_dir: Option<String>,
    /// The configured `agentDir`.
    pub configured_dir: String,
    /// The folder last used, per host.
    pub last_dirs: BTreeMap<String, String>,
}

/// The draft of a new agent, open in the context menu.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentForm {
    pub place: AgentPlace,
    pub host: String,
    pub harness: String,
    /// `""`: the host's default for the harness.
    pub model: String,
    /// The name a person typed (`""`: none, and the agent takes [`Self::suggested`]).
    pub name: String,
    /// The host's next free name for the harness: the name field's placeholder, and the
    /// agent's name when none is typed.
    pub suggested: String,
    pub dir: String,
    /// Whether a person typed the folder (a default one follows the host).
    pub dir_typed: bool,
    pub task: String,
    pub message: String,
    /// Why the last start was refused, until the form changes.
    pub error: Option<String>,
    /// The host and folder of the terminal it was opened beside: the folder is offered on
    /// that host, as many times as the host is picked again.
    pub terminal_host: Option<String>,
    pub terminal_dir: Option<String>,
}

impl AgentForm {
    /// A form at `place` with its defaults: the seed's host and folder, the host's first
    /// available harness, its default model and its suggested name.
    pub fn new(place: AgentPlace, seed: &FormSeed, roster: &[RosterHost]) -> Self {
        let wanted = seed
            .terminal_host
            .clone()
            .unwrap_or_else(|| seed.own_host.clone());
        // A host the rosters don't list (the bus hasn't named this one yet) can start nothing:
        // the first reachable one can.
        let host = if roster.iter().any(|h| h.host.eq_ignore_ascii_case(&wanted)) {
            wanted
        } else {
            roster
                .iter()
                .find(|h| h.reachable)
                .map_or(wanted, |h| h.host.clone())
        };
        let mut form = Self {
            place,
            host,
            harness: String::new(),
            model: String::new(),
            name: String::new(),
            suggested: String::new(),
            dir: String::new(),
            dir_typed: false,
            task: String::new(),
            message: String::new(),
            error: None,
            terminal_host: seed.terminal_host.clone(),
            terminal_dir: seed.terminal_dir.clone(),
        };
        form.dir = form.default_dir(seed);
        form.take_recommendation(roster);
        form
    }

    /// Start from the host's recommended harness and model (its first harness without one).
    fn take_recommendation(&mut self, roster: &[RosterHost]) {
        let Some(host) = self.roster_host(roster) else {
            self.harness.clear();
            self.model.clear();
            return;
        };
        let pick = host
            .recommended
            .clone()
            .filter(|p| host.harnesses.contains(&p.harness));
        self.harness = pick
            .as_ref()
            .map(|p| p.harness.clone())
            .or_else(|| host.harnesses.first().cloned())
            .unwrap_or_default();
        let default_model = host.defaults.get(&self.harness).map(|d| d.model.as_str());
        self.model = pick
            .map(|p| p.model)
            .filter(|m| !m.is_empty() && Some(m.as_str()) != default_model)
            .unwrap_or_default();
        self.drop_unoffered_model(roster);
        self.follow_suggestion(roster);
    }

    fn default_dir(&self, seed: &FormSeed) -> String {
        // The right-clicked terminal's folder is a folder on its own host only.
        let terminal_host = seed.terminal_host.as_deref().unwrap_or(&seed.own_host);
        if let Some(dir) = seed.terminal_dir.as_deref().filter(|d| !d.is_empty()) {
            if self.host.eq_ignore_ascii_case(terminal_host) {
                return dir.to_owned();
            }
        }
        if !seed.configured_dir.is_empty() {
            return seed.configured_dir.clone();
        }
        seed.last_dirs.get(&self.host).cloned().unwrap_or_default()
    }

    fn roster_host<'r>(&self, roster: &'r [RosterHost]) -> Option<&'r RosterHost> {
        roster
            .iter()
            .find(|h| h.host.eq_ignore_ascii_case(&self.host))
    }

    fn follow_suggestion(&mut self, roster: &[RosterHost]) {
        self.suggested = self
            .roster_host(roster)
            .and_then(|h| h.suggested_names.get(&self.harness))
            .cloned()
            .unwrap_or_default();
    }

    /// The name the agent gets: the typed one, else the suggestion.
    pub fn effective_name(&self) -> &str {
        if self.name.is_empty() {
            &self.suggested
        } else {
            &self.name
        }
    }

    /// Follow a new roster: the suggestion, and a model or harness the host no longer offers.
    pub fn refresh(&mut self, roster: &[RosterHost]) {
        let runs_harness = self
            .roster_host(roster)
            .is_some_and(|h| h.harnesses.contains(&self.harness));
        if runs_harness {
            self.drop_unoffered_model(roster);
            self.follow_suggestion(roster);
        } else {
            self.take_recommendation(roster);
        }
    }

    /// Set `field` to `value` (`wall.agent.form set`). A harness or host change drops a model
    /// the new pairing doesn't offer, and moves a suggested name and default folder along.
    pub fn set(
        &mut self,
        field: FormField,
        value: &str,
        seed: &FormSeed,
        roster: &[RosterHost],
    ) -> Result<(), String> {
        self.error = None;
        match field {
            FormField::Name => self.name = value.trim().to_owned(),
            FormField::Host => {
                let Some(listed) = roster.iter().find(|h| h.host.eq_ignore_ascii_case(value))
                else {
                    return Err(format!("no roster for host '{value}'"));
                };
                // The roster's spelling: what the bus and the terminal ids use.
                listed.host.clone_into(&mut self.host);
                if !self.dir_typed {
                    self.dir = self.default_dir(seed);
                }
                let runs_harness = self
                    .roster_host(roster)
                    .is_some_and(|h| h.harnesses.contains(&self.harness));
                if runs_harness {
                    self.drop_unoffered_model(roster);
                    self.follow_suggestion(roster);
                } else {
                    self.take_recommendation(roster);
                }
            }
            FormField::Harness => {
                let offered = self
                    .roster_host(roster)
                    .is_some_and(|h| h.harnesses.iter().any(|x| x == value));
                if !offered {
                    return Err(format!("{} doesn't run '{value}'", self.host));
                }
                value.clone_into(&mut self.harness);
                self.drop_unoffered_model(roster);
                self.follow_suggestion(roster);
            }
            FormField::Model => {
                if !value.is_empty() && !self.models(roster).iter().any(|m| m.model == value) {
                    return Err(format!(
                        "{}'s roster has no {} model '{value}'",
                        self.host, self.harness
                    ));
                }
                value.clone_into(&mut self.model);
            }
            FormField::Dir => {
                self.dir = value.trim().to_owned();
                self.dir_typed = true;
            }
            FormField::Task => value.trim().clone_into(&mut self.task),
            FormField::Message => value.clone_into(&mut self.message),
        }
        Ok(())
    }

    fn drop_unoffered_model(&mut self, roster: &[RosterHost]) {
        if !self.model.is_empty() && !self.models(roster).iter().any(|m| m.model == self.model) {
            self.model.clear();
        }
    }

    /// The roster's models for the form's host and harness.
    pub fn models<'r>(&self, roster: &'r [RosterHost]) -> Vec<&'r RosterModel> {
        self.roster_host(roster)
            .map(|h| {
                // One entry a model: an available one where the roster has it at more than
                // one effort.
                let mut seen: Vec<&RosterModel> = Vec::new();
                for m in h.models.iter().filter(|m| m.harness == self.harness) {
                    match seen.iter_mut().find(|s| s.model == m.model) {
                        Some(kept) if !kept.available && m.available => *kept = m,
                        Some(_) => {}
                        None => seen.push(m),
                    }
                }
                seen
            })
            .unwrap_or_default()
    }

    /// The request the form makes, or why it can't make one yet.
    pub fn request(&self, own_host: &str) -> Result<NewAgentRequest, String> {
        let req = NewAgentRequest {
            name: self.effective_name().to_owned(),
            host: if self.host.eq_ignore_ascii_case(own_host) {
                String::new()
            } else {
                self.host.clone()
            },
            harness: self.harness.clone(),
            model: self.model.clone(),
            effort: String::new(),
            dir: self.dir.clone(),
            task: self.task.clone(),
            // A shell takes no first message: one typed for another harness stays in the draft.
            message: if self.harness == "shell" {
                String::new()
            } else {
                self.message.clone()
            },
            place: self.place.clone(),
        };
        req.check()?;
        Ok(req)
    }

    /// The form's rows in the context menu.
    pub fn menu_items(&self, roster: &[RosterHost], own_host: &str) -> Vec<MenuItem> {
        let set = |field: FormField| {
            vec![
                "wall.agent.form".to_owned(),
                "set".to_owned(),
                field.word().to_owned(),
            ]
        };
        let chip = |field: FormField, value: &str, label: String, on: bool| ChoiceOption {
            id: if value.is_empty() {
                "default".to_owned()
            } else {
                value.to_owned()
            },
            label,
            verb: Some({
                let mut v = set(field);
                v.push(value.to_owned());
                v
            }),
            on,
            custom: false,
        };
        let field = |f: FormField, label: &str, value: &str, placeholder: &str| MenuItem::Field {
            id: f.word().to_owned(),
            label: label.to_owned(),
            value: value.to_owned(),
            placeholder: placeholder.to_owned(),
            verb: set(f),
            submit: vec!["wall.agent.form".to_owned(), "start".to_owned()],
        };
        let mut items = Vec::new();
        if roster.len() > 1 {
            items.push(MenuItem::Choice {
                id: "host".to_owned(),
                label: "host".to_owned(),
                detail: None,
                options: roster
                    .iter()
                    .filter(|h| h.reachable || h.host.eq_ignore_ascii_case(&self.host))
                    .map(|h| {
                        chip(
                            FormField::Host,
                            &h.host,
                            h.host.clone(),
                            h.host.eq_ignore_ascii_case(&self.host),
                        )
                    })
                    .collect(),
                edit: None,
            });
        }
        let harnesses = self
            .roster_host(roster)
            .map(|h| h.harnesses.clone())
            .unwrap_or_default();
        items.push(MenuItem::Choice {
            id: "harness".to_owned(),
            label: "harness".to_owned(),
            detail: None,
            options: harnesses
                .iter()
                .map(|h| chip(FormField::Harness, h, h.clone(), *h == self.harness))
                .collect(),
            edit: None,
        });
        let default_model = self
            .roster_host(roster)
            .and_then(|h| h.defaults.get(&self.harness))
            .map(|d| d.model.clone())
            .filter(|m| !m.is_empty());
        let mut models = vec![chip(
            FormField::Model,
            "",
            default_model
                .as_ref()
                .map_or_else(|| "default".to_owned(), |m| format!("default · {m}")),
            self.model.is_empty(),
        )];
        models.extend(
            self.models(roster)
                .into_iter()
                // The default has its own chip; the unavailable aren't offered.
                .filter(|m| Some(&m.model) != default_model.as_ref() || m.model == self.model)
                .filter(|m| m.available || m.model == self.model)
                .map(|m| {
                    chip(
                        FormField::Model,
                        &m.model,
                        m.model.clone(),
                        m.model == self.model,
                    )
                }),
        );
        // A shell runs no model and takes no first message: no rows for them.
        let shell = self.harness == "shell";
        if !shell {
            items.push(MenuItem::Choice {
                id: "model".to_owned(),
                label: "model".to_owned(),
                detail: None,
                options: models,
                edit: None,
            });
        }
        let name_hint = if self.suggested.is_empty() {
            "a name"
        } else {
            &self.suggested
        };
        items.push(field(FormField::Name, "name", &self.name, name_hint));
        items.push(field(
            FormField::Dir,
            "folder",
            &self.dir,
            "~ (home), or /… ~/…",
        ));
        items.push(field(FormField::Task, "task", &self.task, "none"));
        if !shell {
            items.push(field(FormField::Message, "message", &self.message, "none"));
        }
        items.push(MenuItem::Sep {
            id: "s-start".to_owned(),
        });
        let at = if self.host.is_empty() || self.host.eq_ignore_ascii_case(own_host) {
            String::new()
        } else {
            format!("@{}", self.host)
        };
        items.push(MenuItem::Action {
            id: "start".to_owned(),
            label: format!(
                "start {}{at}",
                if self.effective_name().is_empty() {
                    "agent"
                } else {
                    self.effective_name()
                }
            ),
            verb: vec!["wall.agent.form".to_owned(), "start".to_owned()],
            detail: Some(
                self.error
                    .clone()
                    .unwrap_or_else(|| self.request(own_host).err().unwrap_or_default()),
            )
            .filter(|d| !d.is_empty()),
        });
        items
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roster() -> Vec<RosterHost> {
        let model = |harness: &str, model: &str, available: bool| RosterModel {
            harness: harness.into(),
            model: model.into(),
            effort: String::new(),
            available,
            unavailable: String::new(),
        };
        vec![
            RosterHost {
                host: "hub".into(),
                reachable: true,
                harnesses: vec!["claude".into(), "agy".into(), "shell".into()],
                models: vec![
                    model("claude", "opus", true),
                    model("claude", "sonnet", true),
                    model("agy", "neon", true),
                    model("agy", "carbon", false),
                ],
                defaults: BTreeMap::from([(
                    "claude".to_owned(),
                    SpawnDefault {
                        model: "opus".into(),
                        effort: "high".into(),
                    },
                )]),
                suggested_names: BTreeMap::from([
                    ("claude".to_owned(), "claude-2".to_owned()),
                    ("agy".to_owned(), "agy-1".to_owned()),
                ]),
                recommended: Some(RosterPick {
                    harness: "claude".into(),
                    model: "opus".into(),
                }),
            },
            RosterHost {
                host: "laptop".into(),
                reachable: true,
                harnesses: vec!["claude".into()],
                models: vec![model("claude", "sonnet", true)],
                defaults: BTreeMap::new(),
                suggested_names: BTreeMap::from([("claude".to_owned(), "claude-1".to_owned())]),
                recommended: None,
            },
        ]
    }

    fn seed() -> FormSeed {
        FormSeed {
            own_host: "hub".into(),
            last_dirs: BTreeMap::from([("laptop".to_owned(), "/src/app".to_owned())]),
            ..FormSeed::default()
        }
    }

    #[test]
    fn a_form_starts_from_the_roster_and_the_terminal_it_was_opened_from() {
        let r = roster();
        let canvas = AgentForm::new(AgentPlace::At(Point::new(10.0, 20.0)), &seed(), &r);
        assert_eq!(
            (
                canvas.host.as_str(),
                canvas.harness.as_str(),
                canvas.effective_name()
            ),
            ("hub", "claude", "claude-2")
        );
        assert_eq!(
            canvas.dir, "",
            "no terminal, no agentDir, nothing used on hub: home"
        );

        let mut s = seed();
        s.terminal_dir = Some("/repo".into());
        let beside = AgentForm::new(AgentPlace::Beside("t1".into()), &s, &r);
        assert_eq!(beside.dir, "/repo");

        s.terminal_dir = None;
        s.configured_dir = "/work".into();
        assert_eq!(AgentForm::new(AgentPlace::Anywhere, &s, &r).dir, "/work");
    }

    #[test]
    fn changing_harness_or_host_moves_what_follows_it_and_keeps_what_was_typed() {
        let r = roster();
        let s = seed();
        let mut f = AgentForm::new(AgentPlace::Anywhere, &s, &r);
        f.set(FormField::Model, "sonnet", &s, &r).unwrap();
        f.set(FormField::Harness, "agy", &s, &r).unwrap();
        assert_eq!(
            (f.effective_name(), f.model.as_str()),
            ("agy-1", ""),
            "sonnet isn't agy's"
        );
        assert!(
            f.set(FormField::Model, "carbon", &s, &r).is_ok(),
            "listed, if unavailable"
        );
        assert!(
            f.set(FormField::Model, "opus", &s, &r).is_err(),
            "opus is claude's"
        );

        f.set(FormField::Name, "reviewer", &s, &r).unwrap();
        f.set(FormField::Host, "laptop", &s, &r).unwrap();
        assert_eq!(f.harness, "claude", "laptop runs no agy: its first harness");
        assert_eq!(f.name, "reviewer", "a typed name stays");
        assert_eq!(f.dir, "/src/app", "the folder last used on laptop");
        f.set(FormField::Dir, "/elsewhere", &s, &r).unwrap();
        f.set(FormField::Host, "hub", &s, &r).unwrap();
        assert_eq!(f.dir, "/elsewhere", "a typed folder stays");
        assert!(f.set(FormField::Host, "nowhere", &s, &r).is_err());

        f.set(FormField::Name, "", &s, &r).unwrap();
        assert_eq!(
            f.name, "",
            "an emptied name stays empty while a person edits it"
        );
        assert_eq!(
            f.effective_name(),
            "claude-2",
            "and the agent takes the suggestion"
        );
    }

    #[test]
    fn a_request_round_trips_through_its_verb_line() {
        let req = NewAgentRequest {
            name: "rev".into(),
            host: "laptop".into(),
            harness: "claude".into(),
            model: "sonnet".into(),
            effort: String::new(),
            dir: "/src/my app".into(),
            task: "hub-t1".into(),
            message: "read the brief".into(),
            place: AgentPlace::At(Point::new(-12.5, 40.0)),
        };
        let verb = req.to_verb();
        assert_eq!(verb[0], "wall.agent.new");
        assert_eq!(NewAgentRequest::parse(&verb[1..]).unwrap(), req);
        let beside = NewAgentRequest {
            place: AgentPlace::Beside("gx-lead".into()),
            message: String::new(),
            ..req
        };
        assert_eq!(
            NewAgentRequest::parse(&beside.to_verb()[1..]).unwrap(),
            beside
        );
    }

    #[test]
    fn a_request_the_wall_can_tell_is_wrong_is_refused_before_it_is_sent() {
        let parse = |line: &str| {
            NewAgentRequest::parse(&line.split(' ').map(str::to_owned).collect::<Vec<_>>())
        };
        assert!(parse("ok-name harness=claude").is_ok());
        assert!(parse("bad/name harness=claude").is_err());
        assert!(parse("name").unwrap_err().contains("harness"));
        assert!(parse("name harness=claude at=1").is_err());
        assert!(parse("name harness=claude colour=red").is_err());
        assert!(parse("name harness=claude host=bad.host").is_err());
        // rmuxai's own rules, checked here too, so a form stays open to say why.
        assert!(parse("send harness=claude")
            .unwrap_err()
            .contains("reserved"));
        assert!(parse("name harness=claude host=all").is_err());
        assert!(parse("name harness=claude task=t1")
            .unwrap_err()
            .contains("<host>-t<n>"));
        assert!(parse("name harness=claude task=hub-t0").is_err());
        assert!(parse("name harness=claude task=my-host-t42").is_ok());
        assert!(parse("name harness=claude dir=src/app")
            .unwrap_err()
            .contains("whole path"));
        assert!(parse("name harness=claude dir=~/src").is_ok());
        assert!(parse("name harness=shell -- hello")
            .unwrap_err()
            .contains("no first message"));
    }

    #[test]
    fn the_form_lists_hosts_harnesses_and_available_models_and_says_why_it_cannot_start() {
        let r = roster();
        let s = seed();
        let mut f = AgentForm::new(AgentPlace::Anywhere, &s, &r);
        let items = f.menu_items(&r, "hub");
        let chips = |id: &str| -> Vec<String> {
            items
                .iter()
                .find_map(|i| match i {
                    MenuItem::Choice {
                        id: cid, options, ..
                    } if cid == id => Some(options.iter().map(|o| o.label.clone()).collect()),
                    _ => None,
                })
                .unwrap_or_default()
        };
        assert_eq!(chips("host"), ["hub", "laptop"]);
        assert_eq!(chips("harness"), ["claude", "agy", "shell"]);
        assert_eq!(
            chips("model"),
            ["default · opus", "sonnet"],
            "the default has one chip"
        );
        let start = items.last().unwrap();
        assert!(
            matches!(start, MenuItem::Action { label, detail: None, .. } if label == "start claude-2")
        );

        f.set(FormField::Name, "no good", &s, &r).unwrap();
        let items = f.menu_items(&r, "hub");
        assert!(
            matches!(items.last().unwrap(), MenuItem::Action { detail: Some(d), .. } if d.contains("can't name"))
        );
    }

    #[test]
    fn a_terminals_folder_belongs_to_its_host_and_a_shell_asks_for_no_model() {
        let r = roster();
        let mut s = seed();
        s.terminal_dir = Some("/repo".into());
        let mut f = AgentForm::new(AgentPlace::Beside("t1".into()), &s, &r);
        assert_eq!(f.dir, "/repo");
        f.set(FormField::Host, "laptop", &s, &r).unwrap();
        assert_eq!(
            f.dir, "/src/app",
            "the hub terminal's folder isn't laptop's"
        );
        f.set(FormField::Host, "HUB", &s, &r).unwrap();
        assert_eq!(f.dir, "/repo", "back on its host (named in any case)");

        f.set(FormField::Harness, "shell", &s, &r).unwrap();
        let items = f.menu_items(&r, "hub");
        assert!(!items
            .iter()
            .any(|i| i.id() == "model" || i.id() == "message"));
    }

    #[test]
    fn a_model_the_roster_lists_twice_is_offered_when_either_entry_is_available() {
        let mut r = roster();
        r[0].models.insert(
            0,
            RosterModel {
                harness: "claude".into(),
                model: "sonnet".into(),
                effort: "high".into(),
                available: false,
                unavailable: "over its limit".into(),
            },
        );
        let f = AgentForm::new(AgentPlace::Anywhere, &seed(), &r);
        let sonnet: Vec<_> = f
            .models(&r)
            .into_iter()
            .filter(|m| m.model == "sonnet")
            .collect();
        assert_eq!(sonnet.len(), 1);
        assert!(sonnet[0].available);
    }

    #[test]
    fn an_agent_lands_under_the_id_its_host_gives_its_terminal() {
        assert_eq!(
            agent_terminal_id("rev", "", "hub").as_deref(),
            Some("gx-rev")
        );
        assert_eq!(
            agent_terminal_id("rev", "hub", "hub").as_deref(),
            Some("gx-rev")
        );
        assert_eq!(
            agent_terminal_id("rev", "HUB", "hub").as_deref(),
            Some("gx-rev"),
            "host names compare as rmuxai compares them"
        );
        assert_eq!(
            agent_terminal_id("rev", "laptop", "hub").as_deref(),
            Some("laptop/agents/agent-rev")
        );
    }
}

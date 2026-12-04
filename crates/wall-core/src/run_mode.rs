//! How the wall is running, live or compiled, and the switch between them
//! (`wall.mode`, the topbar's mode button; 2026-11-27).
//!
//! - **Live**: the wall runs from a source tree under makepad's relax JIT, so
//!   an edit saved in that tree patches into the running window. This is the
//!   mode agents edit the wall in.
//! - **Compiled**: the wall runs a built binary, the installed app or a
//!   tree's `target/release`.
//!
//! A switch is one of three: `live` (boot the tree under relax), `compiled`
//! (start the installed build as it is) and `finish` (build the tree, install
//! it, then start that build: the end of a round of live edits). The host
//! starts the new wall beside this one; this one stays until the new one is up
//! and asks it to quit (`GLYPH_WALL_TAKEOVER`, `tools/wall-mode.sh`). So while a switch
//! is under way this wall says so, takes the switcher's progress
//! (`wall.mode report`), and goes back to normal if the switch fails
//! (`wall.mode failed`).
//!
//! A restart (`wall.mode restart`, the topbar's `restart` beside the mode
//! button, 2026-11-28) is the switch into the mode the wall is in: a live wall
//! boots its tree under relax again (what an edit relax holds for a restart
//! needs), a compiled one starts the installed build again.
//!
//! This module is the model: what the wall knows of its own start, whether a
//! switch is under way, and what the button says. Starting processes is the
//! host's (`WallEffect::SwitchMode`).

/// How this wall was started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunMode {
    /// From a source tree under relax: edits patch in live.
    Live,
    /// A built binary.
    Compiled,
}

impl RunMode {
    /// `live` or `compiled`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Compiled => "compiled",
        }
    }
}

/// A switch the wall can be asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModeSwitch {
    /// Boot the tree under relax.
    Live,
    /// Start the installed build, as it is.
    Compiled,
    /// Build the tree, install it, start that build.
    Finish,
}

impl ModeSwitch {
    /// Every switch, as `wall.mode` names them.
    pub const ALL: [Self; 3] = [Self::Live, Self::Compiled, Self::Finish];

    /// `live`, `compiled` or `finish`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Compiled => "compiled",
            Self::Finish => "finish",
        }
    }

    /// The switch `word` names.
    pub fn parse(word: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.as_str() == word)
    }

    /// The mode the wall runs in once the switch lands.
    pub fn lands_in(self) -> RunMode {
        match self {
            Self::Live => RunMode::Live,
            Self::Compiled | Self::Finish => RunMode::Compiled,
        }
    }

    /// Whether the switch runs from a source tree (and so needs one).
    pub fn needs_tree(self) -> bool {
        matches!(self, Self::Live | Self::Finish)
    }

    /// What the switch does, for its reply and the button's hover.
    pub fn doing(self) -> &'static str {
        match self {
            Self::Live => "booting the tree under relax",
            Self::Compiled => "starting the installed build",
            Self::Finish => "building the tree, installing it, then starting that build",
        }
    }
}

/// What the host knows of this wall's own start ([`crate::wall::Wall::set_run_mode`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunModeInfo {
    /// How it was started.
    pub mode: RunMode,
    /// The source tree it came from: the tree relax runs (live), or the one
    /// its build was made from (compiled), when the host can tell.
    pub tree: Option<String>,
    /// The build's stamp (`e9c7f55 wall-live 2026-11-27 15:33`), when it has one.
    pub build: Option<String>,
    /// The command that prints this wall's own output, when it runs in a
    /// terminal (`g3d --ns wall-host capture wall-rs-wall-live`).
    pub log: Option<String>,
}

/// A switch under way.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Switching {
    /// Which.
    pub to: ModeSwitch,
    /// The tree it runs from (empty for `compiled`).
    pub tree: String,
    /// The switcher's latest word (`building`), once it has said one.
    pub progress: Option<String>,
}

/// The topbar's mode button.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModeButton {
    /// What it says: `edit live`, `live · finish`, `switching…`.
    pub label: String,
    /// What a hover says it does.
    pub tooltip: String,
    /// What a click runs; `None` while a switch is under way.
    pub verb: Option<String>,
    /// The wall is live (the button is drawn in the live colour).
    pub live: bool,
}

/// How the wall is running and whether it is switching.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunModeState {
    /// `None` until the host says (a test, a counted run): no switch is offered.
    pub info: Option<RunModeInfo>,
    /// `Some` while a switch is under way.
    pub switching: Option<Switching>,
}

impl RunModeState {
    /// Start a switch: the tree it runs from (`tree`, else the one this wall
    /// came from), or why it cannot start.
    pub fn begin(&mut self, to: ModeSwitch, tree: Option<&str>) -> Result<Switching, String> {
        let Some(info) = &self.info else {
            return Err(
                "this wall was not told how it was started, so it cannot switch".to_string(),
            );
        };
        if let Some(cur) = &self.switching {
            return Err(format!(
                "already switching to {}{}",
                cur.to.as_str(),
                cur.progress
                    .as_ref()
                    .map_or_else(String::new, |p| format!(" ({p})"))
            ));
        }
        let tree = match tree.map(str::trim).filter(|t| !t.is_empty()) {
            Some(t) => t.to_string(),
            None if to.needs_tree() => info.tree.clone().ok_or_else(|| {
                format!(
                    "no source tree known for {}: name one, wall.mode {} <path>",
                    to.as_str(),
                    to.as_str()
                )
            })?,
            None => info.tree.clone().unwrap_or_default(),
        };
        let switching = Switching {
            to,
            tree,
            progress: None,
        };
        self.switching = Some(switching.clone());
        Ok(switching)
    }

    /// The switcher's progress, while a switch is under way.
    pub fn report(&mut self, text: &str) -> Result<ModeSwitch, String> {
        let Some(cur) = &mut self.switching else {
            return Err("no switch is under way".to_string());
        };
        cur.progress = Some(text.trim().to_string());
        Ok(cur.to)
    }

    /// The switch failed: this wall carries on as it was. The switch that
    /// failed, if one was under way.
    pub fn fail(&mut self) -> Option<ModeSwitch> {
        self.switching.take().map(|s| s.to)
    }

    /// The switch a restart is: into the mode this wall is in. `None` when the
    /// host never said how it was started.
    pub fn restart_switch(&self) -> Option<ModeSwitch> {
        Some(match self.info.as_ref()?.mode {
            RunMode::Live => ModeSwitch::Live,
            RunMode::Compiled => ModeSwitch::Compiled,
        })
    }

    /// The topbar's restart button, beside [`Self::button`]: `None` when the
    /// wall cannot switch, or a switch is under way (the mode button says so).
    pub fn restart_button(&self) -> Option<ModeButton> {
        let info = self.info.as_ref()?;
        if self.switching.is_some() {
            return None;
        }
        let live = info.mode == RunMode::Live;
        let tooltip = if live {
            let tree = info.tree.as_deref()?;
            format!(
                "Restart: boot {tree} under relax again, for an edit relax holds until a restart (a struct that changed its layout).\nThe terminals and the layout carry over."
            )
        } else {
            "Restart: start the installed build again.\nThe terminals and the layout carry over."
                .to_string()
        };
        Some(ModeButton {
            label: "restart".to_string(),
            tooltip,
            verb: Some("wall.mode restart".to_string()),
            live,
        })
    }

    /// The topbar's button: `None` when the wall cannot switch.
    pub fn button(&self) -> Option<ModeButton> {
        let info = self.info.as_ref()?;
        let live = info.mode == RunMode::Live;
        if let Some(cur) = &self.switching {
            let label = match cur.to {
                ModeSwitch::Finish => "finishing…",
                ModeSwitch::Live | ModeSwitch::Compiled => "switching…",
            };
            let mut tooltip = format!(
                "Switching to {}: {}",
                cur.to.lands_in().as_str(),
                cur.to.doing()
            );
            if let Some(p) = &cur.progress {
                tooltip.push_str(&format!("\n{p}"));
            }
            tooltip.push_str("\nThis wall stays until the new one is up.");
            return Some(ModeButton {
                label: label.to_string(),
                tooltip,
                verb: None,
                live,
            });
        }
        let tree = info.tree.as_deref()?;
        Some(if live {
            ModeButton {
                label: "live · finish".to_string(),
                tooltip: format!(
                    "Live: edits saved in {tree} patch in as they land.\nFinish: build it, install it, and run that build compiled."
                ),
                verb: Some("wall.mode finish".to_string()),
                live,
            }
        } else {
            ModeButton {
                label: "edit live".to_string(),
                tooltip: format!(
                    "Run this wall from {tree} under relax, so edits saved there patch in live.\nThe terminals and the layout carry over."
                ),
                verb: Some("wall.mode live".to_string()),
                live,
            }
        })
    }

    /// What `wall.mode` says: the mode, the tree, the build, the log, and a
    /// switch under way.
    pub fn describe(&self) -> String {
        let Some(info) = &self.info else {
            return "mode unknown: this wall was not told how it was started".to_string();
        };
        let mut lines = vec![format!("mode {}", info.mode.as_str())];
        lines.push(format!(
            "tree {}",
            info.tree.as_deref().unwrap_or("unknown")
        ));
        if let Some(b) = &info.build {
            lines.push(format!("build {b}"));
        }
        if let Some(l) = &info.log {
            lines.push(format!("log {l}"));
        }
        if let Some(cur) = &self.switching {
            lines.push(format!(
                "switching to {}{}",
                cur.to.as_str(),
                cur.progress
                    .as_ref()
                    .map_or_else(String::new, |p| format!(": {p}"))
            ));
        }
        lines.join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(mode: RunMode, tree: Option<&str>) -> RunModeState {
        RunModeState {
            info: Some(RunModeInfo {
                mode,
                tree: tree.map(str::to_string),
                build: Some("e9c7f55 wall-live 2026-11-27 15:33".to_string()),
                log: Some("g3d --ns wall-host capture wall-rs-wall-live".to_string()),
            }),
            switching: None,
        }
    }

    #[test]
    fn switches_parse_and_say_where_they_land() {
        for s in ModeSwitch::ALL {
            assert_eq!(ModeSwitch::parse(s.as_str()), Some(s));
        }
        assert_eq!(ModeSwitch::parse("jit"), None);
        assert_eq!(ModeSwitch::Live.lands_in(), RunMode::Live);
        assert_eq!(ModeSwitch::Finish.lands_in(), RunMode::Compiled);
        assert!(ModeSwitch::Finish.needs_tree() && !ModeSwitch::Compiled.needs_tree());
    }

    #[test]
    fn the_button_offers_live_when_compiled_and_finish_when_live() {
        let compiled = state(RunMode::Compiled, Some("/src/wall-live"))
            .button()
            .unwrap();
        assert_eq!(
            (
                compiled.label.as_str(),
                compiled.verb.as_deref(),
                compiled.live
            ),
            ("edit live", Some("wall.mode live"), false)
        );
        assert!(
            compiled.tooltip.contains("/src/wall-live"),
            "{}",
            compiled.tooltip
        );
        let live = state(RunMode::Live, Some("/src/wall-live"))
            .button()
            .unwrap();
        assert_eq!(
            (live.label.as_str(), live.verb.as_deref(), live.live),
            ("live · finish", Some("wall.mode finish"), true)
        );
        // No tree, or no word from the host: nothing to offer.
        assert_eq!(state(RunMode::Compiled, None).button(), None);
        assert_eq!(RunModeState::default().button(), None);
    }

    #[test]
    fn a_switch_runs_from_the_tree_named_or_the_one_the_wall_came_from() {
        let mut st = state(RunMode::Compiled, Some("/src/wall-live"));
        let s = st.begin(ModeSwitch::Live, None).unwrap();
        assert_eq!(
            (s.to, s.tree.as_str()),
            (ModeSwitch::Live, "/src/wall-live")
        );
        st.fail();
        let s = st.begin(ModeSwitch::Live, Some("/src/other")).unwrap();
        assert_eq!(s.tree, "/src/other");

        // A tree-less wall can start the installed build, not a live one.
        let mut bare = state(RunMode::Compiled, None);
        let err = bare.begin(ModeSwitch::Finish, None).unwrap_err();
        assert!(err.contains("wall.mode finish <path>"), "{err}");
        assert_eq!(
            bare.switching, None,
            "a refused switch leaves nothing under way"
        );
        assert_eq!(bare.begin(ModeSwitch::Compiled, None).unwrap().tree, "");

        let err = RunModeState::default()
            .begin(ModeSwitch::Live, Some("/x"))
            .unwrap_err();
        assert!(err.contains("cannot switch"), "{err}");
    }

    #[test]
    fn one_switch_at_a_time_with_its_progress_until_it_fails() {
        let mut st = state(RunMode::Live, Some("/src/wall-live"));
        assert!(st.report("building").is_err(), "no switch to report on");
        st.begin(ModeSwitch::Finish, None).unwrap();
        assert_eq!(st.report("building").unwrap(), ModeSwitch::Finish);
        let err = st.begin(ModeSwitch::Live, None).unwrap_err();
        assert_eq!(err, "already switching to finish (building)");
        let b = st.button().unwrap();
        assert_eq!((b.label.as_str(), b.verb.as_deref()), ("finishing…", None));
        assert!(
            b.tooltip.contains("building") && b.tooltip.contains("stays until"),
            "{}",
            b.tooltip
        );
        assert!(
            st.describe().ends_with("switching to finish: building"),
            "{}",
            st.describe()
        );

        assert_eq!(st.fail(), Some(ModeSwitch::Finish));
        assert_eq!(st.fail(), None);
        assert_eq!(
            st.button().unwrap().verb.as_deref(),
            Some("wall.mode finish"),
            "back as it was"
        );
    }

    #[test]
    fn a_restart_is_the_switch_into_the_mode_the_wall_is_in() {
        let live = state(RunMode::Live, Some("/src/wall-live"));
        assert_eq!(live.restart_switch(), Some(ModeSwitch::Live));
        let b = live.restart_button().unwrap();
        assert_eq!(
            (b.label.as_str(), b.verb.as_deref(), b.live),
            ("restart", Some("wall.mode restart"), true)
        );
        assert!(b.tooltip.contains("/src/wall-live"), "{}", b.tooltip);
        let compiled = state(RunMode::Compiled, None);
        assert_eq!(compiled.restart_switch(), Some(ModeSwitch::Compiled));
        assert!(compiled
            .restart_button()
            .unwrap()
            .tooltip
            .contains("installed build"));
        // A live wall with no tree cannot boot it again; a switch under way hides it.
        assert_eq!(state(RunMode::Live, None).restart_button(), None);
        let mut busy = state(RunMode::Live, Some("/src/wall-live"));
        busy.begin(ModeSwitch::Live, None).unwrap();
        assert_eq!(busy.restart_button(), None);
        assert_eq!(RunModeState::default().restart_switch(), None);
    }

    #[test]
    fn describe_names_the_mode_tree_build_and_log() {
        assert_eq!(
            state(RunMode::Live, Some("/src/wall-live")).describe(),
            "mode live\ntree /src/wall-live\nbuild e9c7f55 wall-live 2026-11-27 15:33\nlog g3d --ns wall-host capture wall-rs-wall-live"
        );
        assert!(RunModeState::default()
            .describe()
            .starts_with("mode unknown"));
    }
}

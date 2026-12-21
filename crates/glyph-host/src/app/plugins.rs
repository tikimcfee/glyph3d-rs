//! Dev UI plugins (Tier 2): the initial load, the watched-file reload, the ControlPort
//! commands (`PluginStatus`, `ReloadPlugin`, `ResetPlugin`) and the runtime events a plugin
//! raises. The plugin host itself is `crate::plugin::UiPluginHost`.

use std::path::Path;

use glyph_port::{ControlResponse, WmEvent};

use super::control::json_reply;
use super::StageApp;
use crate::plugin::{PluginFileWatcher, PluginReloadOutcome};

impl StageApp {
    /// At boot: load `--stage-ui-plugin` when dev plugins are on, and watch it.
    pub(super) fn load_initial_ui_plugin(&mut self) {
        if !(self.opts.dev_plugins && self.opts.ui_plugin.is_some()) {
            return;
        }
        match self.ui_plugins.load_from_path(None) {
            Ok(out) => {
                log::info!(
                    "glyph-host: loaded initial UI plugin '{}' (gen={}, {:.1} ms)",
                    out.name,
                    out.gen,
                    out.reload_ms
                );
            }
            Err(err) => {
                log::warn!("glyph-host: initial UI plugin failed: {err}");
            }
        }
        let wake = self.make_wake_fn();
        self.plugin_watcher =
            PluginFileWatcher::start(self.opts.ui_plugin.as_deref(), move || wake());
    }

    /// Reload the watched plugin if its file changed; `true` when it did.
    pub(super) fn poll_plugin_watcher(&mut self) -> bool {
        if !self
            .plugin_watcher
            .as_ref()
            .is_some_and(PluginFileWatcher::take_changed)
        {
            return false;
        }
        if let Err(err) = self.reload_ui_plugin(None) {
            log::warn!("glyph-host: watched UI plugin reload failed: {err}");
        }
        true
    }

    pub(super) fn reload_ui_plugin(
        &mut self,
        path: Option<&Path>,
    ) -> Result<PluginReloadOutcome, String> {
        let res = self.ui_plugins.load_from_path(path);
        match &res {
            Ok(outcome) => {
                // Keep watching synchronized when `--stage-ui-plugin` was configured: retarget on
                // explicit `path` reload, or re-arm after a prior `ResetPlugin`. Leave explicit
                // `--stage-plugin-dir` push mode (where `opts.ui_plugin` is `None`) unwatched so
                // `cargo glyph plugin-watch` never double-loads two generations per edit.
                let should_watch = (path.is_some() && self.plugin_watcher.is_some())
                    || (self.opts.ui_plugin.is_some() && self.plugin_watcher.is_none());
                if should_watch {
                    let wake = self.make_wake_fn();
                    self.plugin_watcher =
                        PluginFileWatcher::start(self.ui_plugins.active_path(), move || wake());
                }
                if let Some(srv) = self.control_server.as_ref() {
                    srv.broadcast_event(&WmEvent::PluginReloaded {
                        gen: outcome.gen,
                        ok: true,
                        name: Some(outcome.name.clone()),
                        error: None,
                    });
                }
            }
            Err(err) => {
                if let Some(srv) = self.control_server.as_ref() {
                    srv.broadcast_event(&WmEvent::PluginReloaded {
                        gen: self.ui_plugins.plugin_gen(),
                        ok: false,
                        name: self.ui_plugins.active_name().map(str::to_owned),
                        error: Some(err.clone()),
                    });
                }
            }
        }
        self.screens.mark_redraw_all();
        res
    }

    pub(super) fn flush_plugin_runtime_events(&mut self) {
        let events = self.ui_plugins.take_runtime_events();
        if events.is_empty() {
            return;
        }
        for ev in events {
            if let Some(ref err) = ev.error {
                log::warn!(
                    "glyph-host: UI plugin runtime rollback (gen={}): {err}",
                    ev.gen
                );
            }
            if let Some(srv) = self.control_server.as_ref() {
                srv.broadcast_event(&WmEvent::PluginReloaded {
                    gen: ev.gen,
                    ok: ev.ok,
                    name: ev.name,
                    error: ev.error,
                });
            }
        }
        self.screens.mark_redraw_all();
    }

    /// `PluginStatus`.
    pub(super) fn plugin_status_reply(&self, id: u64) -> ControlResponse {
        json_reply(id, "plugin_status", self.ui_plugins.status())
    }

    /// `ReloadPlugin { path }`.
    pub(super) fn reload_plugin_reply(&mut self, id: u64, path: Option<String>) -> ControlResponse {
        match self.reload_ui_plugin(path.as_deref().map(Path::new)) {
            Ok(outcome) => json_reply(id, "reload_plugin", outcome),
            Err(e) => ControlResponse::err(id, e),
        }
    }

    /// `ResetPlugin`: back to the built-in chrome, and stop watching until the next explicit
    /// reload so editing an old file does not silently re-enable a plugin.
    pub(super) fn reset_plugin_reply(&mut self, id: u64) -> ControlResponse {
        let gen = self.ui_plugins.reset_to_builtin();
        self.plugin_watcher = None;
        if let Some(srv) = self.control_server.as_ref() {
            srv.broadcast_event(&WmEvent::PluginReloaded {
                gen,
                ok: true,
                name: None,
                error: None,
            });
        }
        ControlResponse::ok(
            id,
            serde_json::json!({
                "gen": gen,
                "using_builtin_fallback": true,
            }),
        )
    }
}

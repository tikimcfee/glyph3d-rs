//! Dev UI plugins (Tier 2): reloading a plugin and forwarding its runtime events.

use super::*;

impl StageApp {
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
                // `stage-live-watch.sh` never double-loads two generations per edit.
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
}

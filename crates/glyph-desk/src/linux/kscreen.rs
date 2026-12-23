//! KDE Plasma (`kscreen-doctor`) layout guard for on-demand virtual monitors (`stage.desk.virtual/v1`).
//!
//! When `xdg-desktop-portal-kde` spawns `Virtual-virtual-xdp-kde-`, KWin switches to its saved
//! N+1 output topology in `kwinoutputconfig.json`. If no clean N+1 profile exists, KWin can
//! re-enable previously-disabled physical monitors or stack the new virtual output directly on
//! top of an existing physical monitor's coordinates.
//!
//! Invariants:
//! - **Startup fixup only:** right after `Virtual-*` spawns, if KWin altered physical monitors
//!   or overlapped `Virtual-*` onto an active physical monitor, issue ONE atomic `kscreen-doctor`
//!   command restoring physical monitors and placing `Virtual-*` cleanly to the right of all
//!   active physical outputs.
//! - **Hands-off mid-session:** never poll or fight the user if they enable/disable physical
//!   monitors on the host while `VIRT` is active.
//! - **Teardown respects live host state:** if no physical monitor's enabled state changed during
//!   the session, do nothing on close (let KWin remove `Virtual-*`). Only if the user deliberately
//!   toggled a physical monitor mid-session and KWin reverts that toggle upon `Virtual-*` removal,
//!   re-apply the live physical layout from just before close.

use std::collections::HashMap;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use serde::Deserialize;

#[derive(Clone, Debug, PartialEq)]
pub struct KscreenOutput {
    pub name: String,
    pub connected: bool,
    pub enabled: bool,
    pub pos: (i32, i32),
    pub size: (u32, u32),
    pub scale: f64,
}

impl KscreenOutput {
    #[must_use]
    pub fn logical_size(&self) -> (i32, i32) {
        let s = if self.scale.is_finite() && self.scale >= 0.25 {
            self.scale
        } else {
            1.0
        };
        let w = (f64::from(self.size.0) / s).round().max(1.0) as i32;
        let h = (f64::from(self.size.1) / s).round().max(1.0) as i32;
        (w, h)
    }

    #[must_use]
    pub fn is_virtual(&self) -> bool {
        is_virtual_output_name(&self.name)
    }
}

#[must_use]
pub fn is_virtual_output_name(name: &str) -> bool {
    name.starts_with("Virtual-")
}

#[derive(Deserialize)]
struct RawKscreenDoc {
    outputs: Vec<RawKscreenOutput>,
}

#[derive(Deserialize)]
struct RawKscreenOutput {
    name: String,
    #[serde(default)]
    connected: bool,
    #[serde(default)]
    enabled: bool,
    #[serde(default)]
    pos: RawPos,
    #[serde(default)]
    size: RawSize,
    #[serde(default = "default_scale")]
    scale: f64,
}

#[derive(Default, Deserialize)]
struct RawPos {
    x: i32,
    y: i32,
}

#[derive(Default, Deserialize)]
struct RawSize {
    width: u32,
    height: u32,
}

const fn default_scale() -> f64 {
    1.0
}

fn parse_kscreen_json(raw: &[u8]) -> Result<Vec<KscreenOutput>, String> {
    let doc: RawKscreenDoc =
        serde_json::from_slice(raw).map_err(|e| format!("parse kscreen-doctor -j: {e}"))?;
    Ok(doc
        .outputs
        .into_iter()
        .map(|o| KscreenOutput {
            name: o.name,
            connected: o.connected,
            enabled: o.enabled,
            pos: (o.pos.x, o.pos.y),
            size: (o.size.width, o.size.height),
            scale: o.scale,
        })
        .collect())
}

fn query_kscreen_outputs() -> Option<Vec<KscreenOutput>> {
    let out = Command::new("kscreen-doctor").arg("-j").output().ok()?;
    if !out.status.success() {
        return None;
    }
    match parse_kscreen_json(&out.stdout) {
        Ok(list) => Some(list),
        Err(err) => {
            log::warn!("g3d-desk kscreen: {err}");
            None
        }
    }
}

fn apply_kscreen_args(args: &[String]) -> Result<(), String> {
    if args.is_empty() {
        return Ok(());
    }
    let out = Command::new("kscreen-doctor")
        .args(args)
        .output()
        .map_err(|e| format!("run kscreen-doctor: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "kscreen-doctor exited {}: {}",
            out.status,
            stderr.trim()
        ));
    }
    Ok(())
}

const fn rects_overlap(a: (i32, i32, i32, i32), b: (i32, i32, i32, i32)) -> bool {
    a.0 < b.0 + b.2 && a.0 + a.2 > b.0 && a.1 < b.1 + b.3 && a.1 + a.3 > b.1
}

/// Pure layout planner: decide whether KWin mutated physical monitors or overlapped the new
/// virtual output upon spawn, and return `(virtual_output_name, atomic_kscreen_args)`.
#[must_use]
pub fn compute_startup_fixup_args(
    before: &[KscreenOutput],
    after: &[KscreenOutput],
    virtual_name_hint: Option<&str>,
) -> (Option<String>, Vec<String>) {
    let before_names: HashMap<&str, &KscreenOutput> =
        before.iter().map(|o| (o.name.as_str(), o)).collect();
    let after_names: HashMap<&str, &KscreenOutput> =
        after.iter().map(|o| (o.name.as_str(), o)).collect();

    let virt_out = virtual_name_hint
        .and_then(|hint| after_names.get(hint).copied())
        .or_else(|| {
            after
                .iter()
                .find(|o| o.is_virtual() && !before_names.contains_key(o.name.as_str()))
        })
        .or_else(|| after.iter().find(|o| o.is_virtual()));

    let virt_name = virt_out.map(|o| o.name.clone());

    let before_physical: Vec<&KscreenOutput> = before
        .iter()
        .filter(|o| !o.is_virtual() && o.connected)
        .collect();

    let mut needs_fix = false;
    for b in &before_physical {
        if let Some(a) = after_names.get(b.name.as_str()) {
            if a.enabled != b.enabled || (b.enabled && a.pos != b.pos) {
                needs_fix = true;
            }
        }
    }

    if let Some(v) = virt_out {
        if !v.enabled {
            needs_fix = true;
        } else {
            let (vw, vh) = v.logical_size();
            let v_rect = (v.pos.0, v.pos.1, vw, vh);
            for other in before.iter().filter(|o| o.enabled && o.name != v.name) {
                let (ow, oh) = other.logical_size();
                if rects_overlap(v_rect, (other.pos.0, other.pos.1, ow, oh)) {
                    needs_fix = true;
                    break;
                }
            }
        }
    }

    if !needs_fix {
        return (virt_name, Vec::new());
    }

    // Place the new virtual output past ALL previously-enabled outputs (including any other live
    // virtual outputs so two concurrent VIRT sessions never overlap, J6).
    let max_right = before
        .iter()
        .filter(|o| o.enabled && virt_name.as_deref() != Some(o.name.as_str()))
        .map(|o| o.pos.0 + o.logical_size().0)
        .max()
        .unwrap_or(0);

    let mut args = Vec::new();
    for b in &before_physical {
        if b.enabled {
            args.push(format!("output.{}.enable", b.name));
            args.push(format!(
                "output.{}.position.{},{}",
                b.name, b.pos.0, b.pos.1
            ));
        } else {
            args.push(format!("output.{}.disable", b.name));
        }
    }
    if let Some(ref vname) = virt_name {
        args.push(format!("output.{vname}.enable"));
        args.push(format!("output.{vname}.position.{max_right},0"));
    }
    (virt_name, args)
}

/// Pure teardown planner: if the user deliberately toggled any physical monitor's `enabled` state
/// during the virtual session (`before_start` -> `before_close`), and KWin reverted that change
/// upon virtual-output removal (`after_close`), return atomic args preserving the user's live
/// physical layout (`before_close`). If the user did not toggle physical monitors mid-session,
/// returns empty args (hands off).
#[must_use]
pub fn compute_teardown_preserve_args(
    before_start: &[KscreenOutput],
    before_close: &[KscreenOutput],
    after_close: &[KscreenOutput],
) -> Vec<String> {
    let start_phys: HashMap<&str, &KscreenOutput> = before_start
        .iter()
        .filter(|o| !o.is_virtual() && o.connected)
        .map(|o| (o.name.as_str(), o))
        .collect();
    let close_phys: Vec<&KscreenOutput> = before_close
        .iter()
        .filter(|o| !o.is_virtual() && o.connected)
        .collect();
    let after_phys: HashMap<&str, &KscreenOutput> = after_close
        .iter()
        .filter(|o| !o.is_virtual() && o.connected)
        .map(|o| (o.name.as_str(), o))
        .collect();

    let user_toggled_physical = close_phys.iter().any(|c| {
        start_phys
            .get(c.name.as_str())
            .is_some_and(|s| s.enabled != c.enabled)
    });
    if !user_toggled_physical {
        return Vec::new();
    }

    let kwin_reverted = close_phys.iter().any(|c| {
        after_phys
            .get(c.name.as_str())
            .is_some_and(|a| a.enabled != c.enabled)
    });
    if !kwin_reverted {
        return Vec::new();
    }

    let mut args = Vec::new();
    for c in &close_phys {
        if c.enabled {
            args.push(format!("output.{}.enable", c.name));
            args.push(format!(
                "output.{}.position.{},{}",
                c.name, c.pos.0, c.pos.1
            ));
        } else {
            args.push(format!("output.{}.disable", c.name));
        }
    }
    args
}

/// Format a percentage scale (`100` = `1`, `150` = `1.5`, `200` = `2`) for `kscreen-doctor`.
#[must_use]
pub fn format_scale_arg(scale_pct: u16) -> String {
    let clamped = scale_pct.clamp(100, 300);
    if clamped.is_multiple_of(100) {
        format!("{}", clamped / 100)
    } else if clamped.is_multiple_of(10) {
        format!("{}.{}", clamped / 100, (clamped % 100) / 10)
    } else {
        format!("{}.{:02}", clamped / 100, clamped % 100)
    }
}

/// Guard for one Linux `stage.desk.virtual/v1` session on KDE Plasma.
pub struct KscreenVirtualGuard {
    before_start: Vec<KscreenOutput>,
    virtual_name: Option<String>,
    last_scale_pct: u16,
}

impl KscreenVirtualGuard {
    /// Snapshot physical monitors right before opening the virtual portal session.
    /// Returns `None` on non-KDE compositors where `kscreen-doctor` is absent.
    #[must_use]
    pub fn capture_before() -> Option<Self> {
        let before_start = query_kscreen_outputs()?;
        Some(Self {
            before_start,
            virtual_name: None,
            last_scale_pct: 100,
        })
    }

    /// Reconcile KWin's layout ONCE right after the virtual output spawns so disabled physical
    /// monitors stay off and `Virtual-*` never overlaps active monitors.
    pub fn reconcile_after_spawn(&mut self, virtual_name_hint: Option<&str>) {
        let Some(after) = query_kscreen_outputs() else {
            return;
        };
        let (virt_name, args) =
            compute_startup_fixup_args(&self.before_start, &after, virtual_name_hint);
        self.virtual_name = virt_name;
        if args.is_empty() {
            log::info!(
                "g3d-desk kscreen: virtual output {:?} layout already clean",
                self.virtual_name
            );
            return;
        }
        log::info!(
            "g3d-desk kscreen: fixing virtual output {:?} topology ({})",
            self.virtual_name,
            args.join(" ")
        );
        if let Err(err) = apply_kscreen_args(&args) {
            log::warn!("g3d-desk kscreen startup fixup failed: {err}");
        }
    }

    /// Apply viewer display scale (e.g. `200` for Retina 2.0×) to the virtual output so Wayland
    /// apps render at readable HiDPI scale instead of tiny 1× text.
    pub fn apply_virtual_scale(&mut self, scale_pct: u16) {
        if scale_pct == 0 {
            return;
        }
        let clamped = scale_pct.clamp(100, 300);
        if clamped == self.last_scale_pct {
            return;
        }
        let Some(ref vname) = self.virtual_name else {
            return;
        };
        let scale_str = format_scale_arg(clamped);
        let args = vec![format!("output.{vname}.scale.{scale_str}")];
        log::info!("g3d-desk kscreen: setting {vname} scale -> {scale_str}");
        match apply_kscreen_args(&args) {
            Ok(()) => self.last_scale_pct = clamped,
            Err(err) => log::warn!("g3d-desk kscreen scale {scale_str} failed: {err}"),
        }
    }

    /// Snapshot live physical outputs right BEFORE dropping the portal session so we know whether
    /// the user deliberately toggled any physical monitor during the session.
    #[must_use]
    pub fn snapshot_before_close(&self) -> Option<Vec<KscreenOutput>> {
        query_kscreen_outputs()
    }

    /// Run right AFTER dropping the portal session: hands off in normal runs; only preserves
    /// physical monitor toggles the user made mid-session if KWin reverted them upon closing
    /// `Virtual-*`.
    pub fn preserve_user_changes_after_drop(self, before_close: Option<Vec<KscreenOutput>>) {
        let Some(before_close) = before_close else {
            return;
        };
        let start_phys: HashMap<&str, bool> = self
            .before_start
            .iter()
            .filter(|o| !o.is_virtual() && o.connected)
            .map(|o| (o.name.as_str(), o.enabled))
            .collect();
        let any_user_toggle = before_close.iter().any(|c| {
            !c.is_virtual()
                && c.connected
                && start_phys
                    .get(c.name.as_str())
                    .is_some_and(|&was| was != c.enabled)
        });
        if !any_user_toggle {
            return;
        }

        // Wait briefly (bounded 600 ms) for KWin to finish tearing down the virtual output before
        // checking whether KWin reverted the user's mid-session physical monitor change.
        let deadline = Instant::now() + Duration::from_millis(600);
        let mut after_close = None;
        while Instant::now() < deadline {
            if let Some(now) = query_kscreen_outputs() {
                let virt_gone = match self.virtual_name.as_deref() {
                    Some(vn) => !now.iter().any(|o| o.name == vn),
                    None => !now.iter().any(KscreenOutput::is_virtual),
                };
                after_close = Some(now);
                if virt_gone {
                    break;
                }
            }
            thread::sleep(Duration::from_millis(50));
        }

        let Some(after_close) = after_close else {
            return;
        };
        let args = compute_teardown_preserve_args(&self.before_start, &before_close, &after_close);
        if args.is_empty() {
            return;
        }
        log::info!(
            "g3d-desk kscreen: preserving mid-session physical monitor changes ({})",
            args.join(" ")
        );
        if let Err(err) = apply_kscreen_args(&args) {
            log::warn!("g3d-desk kscreen teardown preserve failed: {err}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn out(
        name: &str,
        enabled: bool,
        pos: (i32, i32),
        size: (u32, u32),
        scale: f64,
    ) -> KscreenOutput {
        KscreenOutput {
            name: name.to_owned(),
            connected: true,
            enabled,
            pos,
            size,
            scale,
        }
    }

    #[test]
    fn parses_kscreen_json_and_computes_fractional_logical_size() {
        let json = br#"{
            "outputs": [
                {"name": "DP-1", "connected": true, "enabled": true, "pos": {"x": 0, "y": 0}, "size": {"width": 3840, "height": 2160}, "scale": 1.5},
                {"name": "HDMI-A-1", "connected": true, "enabled": false, "pos": {"x": -7040, "y": -827}, "size": {"width": 1920, "height": 1080}, "scale": 1}
            ]
        }"#;
        let parsed = parse_kscreen_json(json).expect("parse");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].logical_size(), (2560, 1440));
        assert!(!parsed[1].enabled);
    }

    #[test]
    fn startup_fixup_keeps_disabled_monitor_off_and_unoverlaps_virtual_output() {
        // Exact reproduction of KWin's 4-output bug: HDMI-A-1 turned on at (0,360), DP-1 shifted
        // to (1920,0), and DP-3 + Virtual-virtual-xdp-kde- both stacked at (4480,0).
        let before = vec![
            out("DP-1", true, (0, 0), (3840, 2160), 1.5),
            out("DP-3", true, (2560, 360), (1920, 1080), 1.0),
            out("HDMI-A-1", false, (-7040, -827), (1920, 1080), 1.0),
        ];
        let after = vec![
            out("DP-1", true, (1920, 0), (3840, 2160), 1.5),
            out("HDMI-A-1", true, (0, 360), (1920, 1080), 1.0),
            out("DP-3", true, (4480, 0), (1920, 1080), 1.0),
            out(
                "Virtual-virtual-xdp-kde-",
                true,
                (4480, 0),
                (1920, 1080),
                1.0,
            ),
        ];

        let (vname, args) =
            compute_startup_fixup_args(&before, &after, Some("Virtual-virtual-xdp-kde-"));
        assert_eq!(vname.as_deref(), Some("Virtual-virtual-xdp-kde-"));
        assert!(args.contains(&"output.HDMI-A-1.disable".to_owned()));
        assert!(args.contains(&"output.DP-1.position.0,0".to_owned()));
        assert!(args.contains(&"output.DP-3.position.2560,360".to_owned()));
        assert!(args.contains(&"output.Virtual-virtual-xdp-kde-.position.4480,0".to_owned()));
    }

    #[test]
    fn startup_fixup_is_noop_when_kwin_places_virtual_cleanly() {
        let before = vec![
            out("DP-1", true, (0, 0), (3840, 2160), 1.5),
            out("DP-3", true, (2560, 360), (1920, 1080), 1.0),
            out("HDMI-A-1", false, (-7040, -827), (1920, 1080), 1.0),
        ];
        let after = vec![
            out("DP-1", true, (0, 0), (3840, 2160), 1.5),
            out("DP-3", true, (2560, 360), (1920, 1080), 1.0),
            out("HDMI-A-1", false, (-7040, -827), (1920, 1080), 1.0),
            out(
                "Virtual-virtual-xdp-kde-",
                true,
                (4480, 0),
                (1920, 1080),
                1.0,
            ),
        ];
        let (vname, args) =
            compute_startup_fixup_args(&before, &after, Some("Virtual-virtual-xdp-kde-"));
        assert_eq!(vname.as_deref(), Some("Virtual-virtual-xdp-kde-"));
        assert!(args.is_empty());
    }

    #[test]
    fn teardown_is_noop_without_mid_session_user_toggle_and_preserves_mid_session_enable() {
        let start = vec![
            out("DP-1", true, (0, 0), (3840, 2160), 1.5),
            out("DP-3", true, (2560, 360), (1920, 1080), 1.0),
            out("HDMI-A-1", false, (-1920, 360), (1920, 1080), 1.0),
        ];
        // Case A: user did not toggle any physical monitor mid-session.
        let close_same = vec![
            out("DP-1", true, (0, 0), (3840, 2160), 1.5),
            out("DP-3", true, (2560, 360), (1920, 1080), 1.0),
            out("HDMI-A-1", false, (-1920, 360), (1920, 1080), 1.0),
            out(
                "Virtual-virtual-xdp-kde-",
                true,
                (4480, 0),
                (1920, 1080),
                1.0,
            ),
        ];
        assert!(compute_teardown_preserve_args(&start, &close_same, &start).is_empty());

        // Case B: user turned HDMI-A-1 ON mid-session at (-1920, 360), then closing VIRT caused
        // KWin to load its stale 3-output profile with HDMI-A-1 disabled again!
        let close_user_enabled = vec![
            out("DP-1", true, (0, 0), (3840, 2160), 1.5),
            out("DP-3", true, (2560, 360), (1920, 1080), 1.0),
            out("HDMI-A-1", true, (-1920, 360), (1920, 1080), 1.0),
            out(
                "Virtual-virtual-xdp-kde-",
                true,
                (4480, 0),
                (1920, 1080),
                1.0,
            ),
        ];
        let args = compute_teardown_preserve_args(&start, &close_user_enabled, &start);
        assert!(args.contains(&"output.HDMI-A-1.enable".to_owned()));
        assert!(args.contains(&"output.HDMI-A-1.position.-1920,360".to_owned()));
        assert!(args.contains(&"output.DP-1.position.0,0".to_owned()));
        assert!(args.contains(&"output.DP-3.position.2560,360".to_owned()));
    }

    #[test]
    fn format_scale_arg_trims_trailing_zeroes() {
        assert_eq!(format_scale_arg(100), "1");
        assert_eq!(format_scale_arg(150), "1.5");
        assert_eq!(format_scale_arg(125), "1.25");
        assert_eq!(format_scale_arg(200), "2");
        assert_eq!(format_scale_arg(50), "1");
        assert_eq!(format_scale_arg(400), "3");
    }
}

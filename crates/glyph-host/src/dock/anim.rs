//! Critically damped `glyph-motion` spring animations for the Stage dock sidebar:
//! - Whole-sidebar collapse/expand drawer slide (`Super+B` / `dock:toggle_collapse`) with
//!   C0-continuous handoff to the edge pull-tab at `DRAWER_TAB_HANDOFF`.
//! - Clipped drawer disclose/collapse for `GROUPS` sections (machine fold, group fold, `Hidden`
//!   toggle) and individual card open/close in both `OTHER WINDOWS` and `GROUPS`, with exiting
//!   ghost retention and velocity-conserving mid-flight reversal.

use std::collections::{HashMap, HashSet};
use std::hash::Hash;

use glyph_motion::spring::Value as SpringValue;
use glyph_motion::tokens::{GLIDE, SETTLE};
use glyph_ui::{
    DockHiddenTerminalEntry, DockRowReveal, DockSide, DockSidebarModel, DockSurfaceEntry,
    DOCK_COLLAPSED_TAB_SIZE,
};
use glyph_wm::Rect2D;

use super::config::effective_dock_width;

/// Spring settle threshold for normalized `[0.0, 1.0]` progress values.
const PROGRESS_EPS: f32 = 0.002;
/// Fraction of `drawer_open` where the sliding sidebar hands off cleanly to the edge pull-tab
/// (both sit at `0 px` visible at this boundary).
pub const DRAWER_TAB_HANDOFF: f32 = 0.08;

/// Resolved visual frame for the dock layer surface during resting or sliding drawer states.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DockDrawerFrame {
    /// Draw the full expanded sidebar at `rect` (`settling == true` while mid-slide).
    Sidebar { rect: Rect2D, settling: bool },
    /// Draw the compact collapsed edge pull-tab at `rect` (`settling == true` while mid-slide).
    CollapsedTab { rect: Rect2D, settling: bool },
}

impl DockDrawerFrame {
    /// Screen-space logical rect where the dock layer is drawn and hit-tested this frame.
    #[must_use]
    pub const fn rect(self) -> Rect2D {
        match self {
            Self::Sidebar { rect, .. } | Self::CollapsedTab { rect, .. } => rect,
        }
    }
}

/// Resolve the dock's visual draw rect and mode (`Sidebar` vs `CollapsedTab`) from its spring
/// progress `open_t` (`0.0` = collapsed, `1.0` = expanded).
///
/// At rest (`!is_animating`), returns `placed_rect` verbatim so layout matches `WmState`.
/// While animating, slides the full sidebar smoothly off/onto its screen edge across
/// `(DRAWER_TAB_HANDOFF..=1.0]` and slides the compact pull-tab smoothly out/in across
/// `[0.0..=DRAWER_TAB_HANDOFF]`, meeting continuously at `0 px` visible at `DRAWER_TAB_HANDOFF`.
#[must_use]
pub fn dock_drawer_frame(
    side: DockSide,
    configured_width: f32,
    logical_size: (f32, f32),
    placed_rect: Rect2D,
    open_t: f32,
    is_animating: bool,
) -> DockDrawerFrame {
    let open = if open_t.is_finite() {
        open_t.clamp(0.0, 1.0)
    } else {
        1.0
    };
    if !is_animating {
        return if open < 0.5 {
            DockDrawerFrame::CollapsedTab {
                rect: placed_rect,
                settling: false,
            }
        } else {
            DockDrawerFrame::Sidebar {
                rect: placed_rect,
                settling: false,
            }
        };
    }

    let vw = if logical_size.0.is_finite() {
        logical_size.0.max(0.0)
    } else {
        0.0
    };
    let vh = if logical_size.1.is_finite() {
        logical_size.1.max(0.0)
    } else {
        0.0
    };

    if open > DRAWER_TAB_HANDOFF {
        let full_w = effective_dock_width(configured_width, vw);
        let slide_t = ((open - DRAWER_TAB_HANDOFF) / (1.0 - DRAWER_TAB_HANDOFF)).clamp(0.0, 1.0);
        let x = match side {
            DockSide::Left => -full_w * (1.0 - slide_t),
            DockSide::Right => vw - full_w * slide_t,
        };
        DockDrawerFrame::Sidebar {
            rect: Rect2D::new(x, 0.0, full_w, vh),
            settling: true,
        }
    } else {
        let (tab_w, tab_h) = DOCK_COLLAPSED_TAB_SIZE;
        let tab_t = (1.0 - open / DRAWER_TAB_HANDOFF).clamp(0.0, 1.0);
        let tab_y = ((vh - tab_h) * 0.5).max(0.0);
        let x = match side {
            DockSide::Left => -tab_w * (1.0 - tab_t),
            DockSide::Right => vw - tab_w * tab_t,
        };
        DockDrawerFrame::CollapsedTab {
            rect: Rect2D::new(x, tab_y, tab_w, tab_h),
            settling: true,
        }
    }
}

/// Stable reconciliation identity for every row in the dock's `GROUPS` tree.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum DockGroupRowKey {
    Machine(String),
    Group(String),
    Terminal(String),
}

fn group_row_key(entry: &DockHiddenTerminalEntry) -> DockGroupRowKey {
    if entry.machine.is_some() {
        DockGroupRowKey::Machine(entry.termd_id.trim().to_ascii_lowercase())
    } else if entry.group.is_some() {
        DockGroupRowKey::Group(entry.termd_id.clone())
    } else {
        DockGroupRowKey::Terminal(entry.termd_id.clone())
    }
}

#[derive(Clone, Debug)]
struct RevealSlot<K, T> {
    key: K,
    entry: T,
    spring: SpringValue,
    group: u32,
    exiting: bool,
}

#[derive(Clone, Debug)]
struct RevealListState<K, T> {
    seeded: bool,
    next_group_id: u32,
    slots: Vec<RevealSlot<K, T>>,
}

impl<K, T> Default for RevealListState<K, T> {
    fn default() -> Self {
        Self {
            seeded: false,
            next_group_id: 1,
            slots: Vec::new(),
        }
    }
}

impl<K: Clone + Eq + Hash, T: Clone> RevealListState<K, T> {
    fn alloc_group_id(&mut self) -> u32 {
        let id = self.next_group_id.max(1);
        self.next_group_id = id.wrapping_add(1).max(1);
        id
    }

    fn is_animating(&self) -> bool {
        self.slots
            .iter()
            .any(|s| s.exiting || s.spring.is_moving() || s.spring.x < 0.999)
    }

    /// Drop all in-flight reveals and clear the reconciliation seed so the next rendered
    /// Workspace frame reseeds cleanly at rest without resurrecting stale rows closed while
    /// hidden (e.g. on the Apps tab, while collapsed, or across a sort change).
    fn snap(&mut self) -> bool {
        let was_animating = self.is_animating();
        self.slots.clear();
        self.seeded = false;
        was_animating
    }

    fn step(&mut self, dt_secs: f32) -> (bool, bool) {
        if dt_secs <= 0.0 || !dt_secs.is_finite() {
            return (false, self.is_animating());
        }
        let mut changed = false;
        let mut still_animating = false;
        for slot in &mut self.slots {
            if slot.exiting || slot.spring.is_moving() {
                let prev_x = slot.spring.x;
                let spring = if slot.exiting {
                    SETTLE.exit
                } else {
                    SETTLE.enter
                };
                let moving = slot.spring.advance(spring, dt_secs, PROGRESS_EPS);
                if (slot.spring.x - prev_x).abs() > 1e-6 || !moving {
                    changed = true;
                }
                if moving {
                    still_animating = true;
                } else if !slot.exiting {
                    slot.group = 0;
                }
            }
        }
        let before = self.slots.len();
        self.slots
            .retain(|s| !(s.exiting && !s.spring.is_moving() && s.spring.x <= PROGRESS_EPS));
        if self.slots.len() != before {
            changed = true;
        }
        still_animating |= self.is_animating();
        (changed, still_animating)
    }

    /// Reconcile `target` live entries against previously rendered slots, retaining freshly
    /// disappeared runs as exiting ghosts and animating newly appeared runs from `0.0 -> 1.0`.
    fn reconcile(
        &mut self,
        target: &mut Vec<T>,
        anim_enabled: bool,
        key_of: impl Fn(&T) -> K,
        set_reveal: impl Fn(&mut T, Option<DockRowReveal>),
    ) {
        if !self.seeded || !anim_enabled {
            self.slots.clear();
            for entry in target.iter_mut() {
                set_reveal(entry, None);
                self.slots.push(RevealSlot {
                    key: key_of(entry),
                    entry: entry.clone(),
                    spring: SpringValue::rest(1.0),
                    group: 0,
                    exiting: false,
                });
            }
            self.seeded = true;
            return;
        }

        // Fast path at rest when keys and order are unchanged (e.g. uncached frames with live apps
        // or armed kill): refresh live slot entries in place with zero hash-container allocations.
        if !self.is_animating()
            && target.len() == self.slots.len()
            && target
                .iter()
                .zip(self.slots.iter())
                .all(|(entry, slot)| key_of(entry) == slot.key)
        {
            for (entry, slot) in target.iter_mut().zip(self.slots.iter_mut()) {
                set_reveal(entry, None);
                slot.entry = entry.clone();
            }
            return;
        }

        let target_keys: HashSet<K> = target.iter().map(&key_of).collect();
        let prev_slots = std::mem::take(&mut self.slots);

        let mut prev_by_key: HashMap<K, (SpringValue, u32, bool)> =
            HashMap::with_capacity(prev_slots.len());
        let mut ghosts_by_anchor: HashMap<Option<K>, Vec<RevealSlot<K, T>>> = HashMap::new();
        let mut last_anchor: Option<K> = None;
        let mut fresh_exit_group: Option<u32> = None;

        for mut slot in prev_slots {
            if target_keys.contains(&slot.key) {
                last_anchor = Some(slot.key.clone());
                fresh_exit_group = None;
                prev_by_key.insert(slot.key, (slot.spring, slot.group, slot.exiting));
                continue;
            }
            if slot.exiting {
                fresh_exit_group = None;
                if slot.spring.is_moving() || slot.spring.x > PROGRESS_EPS {
                    ghosts_by_anchor
                        .entry(last_anchor.clone())
                        .or_default()
                        .push(slot);
                }
                continue;
            }
            // Freshly disappearing live row: retain as an exiting ghost anchored after the last
            // surviving row above it. Contiguous resting rows share one fresh drawer group ID so
            // they slide together as a single clipped block with identical spring progress.
            if slot.spring.x <= PROGRESS_EPS {
                fresh_exit_group = None;
                continue;
            }
            let was_at_rest = !slot.spring.is_moving() && (slot.spring.x - 1.0).abs() < 1e-4;
            let group = if was_at_rest {
                *fresh_exit_group.get_or_insert_with(|| self.alloc_group_id())
            } else {
                fresh_exit_group = None;
                if slot.group != 0 {
                    slot.group
                } else {
                    self.alloc_group_id()
                }
            };
            slot.spring.retarget(0.0);
            slot.group = group;
            slot.exiting = true;
            ghosts_by_anchor
                .entry(last_anchor.clone())
                .or_default()
                .push(slot);
        }

        let mut next_slots = Vec::with_capacity(target.len() + 8);
        if let Some(top_ghosts) = ghosts_by_anchor.remove(&None) {
            next_slots.extend(top_ghosts);
        }

        let mut active_enter_group: Option<u32> = None;
        let mut reversed_groups: HashMap<u32, u32> = HashMap::new();
        for mut entry in target.drain(..) {
            set_reveal(&mut entry, None);
            let key = key_of(&entry);
            let slot = if let Some((mut spring, mut group, was_exiting)) = prev_by_key.remove(&key)
            {
                active_enter_group = None;
                if was_exiting {
                    spring.retarget(1.0);
                    group = if group != 0 {
                        *reversed_groups
                            .entry(group)
                            .or_insert_with(|| self.alloc_group_id())
                    } else {
                        self.alloc_group_id()
                    };
                } else if !spring.is_moving() && (spring.x - 1.0).abs() < 1e-4 {
                    spring = SpringValue::rest(1.0);
                    group = 0;
                }
                RevealSlot {
                    key: key.clone(),
                    entry,
                    spring,
                    group,
                    exiting: false,
                }
            } else {
                let group = *active_enter_group.get_or_insert_with(|| self.alloc_group_id());
                RevealSlot {
                    key: key.clone(),
                    entry,
                    spring: SpringValue {
                        x: 0.0,
                        v: 0.0,
                        to: 1.0,
                    },
                    group,
                    exiting: false,
                }
            };
            next_slots.push(slot);

            if let Some(after_ghosts) = ghosts_by_anchor.remove(&Some(key)) {
                active_enter_group = None;
                next_slots.extend(after_ghosts);
            }
        }
        for (_, leftover) in ghosts_by_anchor {
            next_slots.extend(leftover);
        }

        self.slots = next_slots;
        target.reserve(self.slots.len());
        for slot in &self.slots {
            let mut out = slot.entry.clone();
            let reveal = if slot.exiting || slot.spring.is_moving() || slot.spring.x < 0.999 {
                Some(DockRowReveal {
                    progress: slot.spring.x.clamp(0.0, 1.0),
                    group: slot.group,
                    exiting: slot.exiting,
                })
            } else {
                None
            };
            set_reveal(&mut out, reveal);
            target.push(out);
        }
    }
}

/// Complete per-output animation state owned by [`super::DockController`].
#[derive(Clone, Debug)]
pub(super) struct DockAnimator {
    drawer_open: SpringValue,
    surfaces: RevealListState<u64, DockSurfaceEntry>,
    groups: RevealListState<DockGroupRowKey, DockHiddenTerminalEntry>,
}

impl DockAnimator {
    #[must_use]
    pub(super) fn new(collapsed: bool) -> Self {
        Self {
            drawer_open: SpringValue::rest(if collapsed { 0.0 } else { 1.0 }),
            surfaces: RevealListState::default(),
            groups: RevealListState::default(),
        }
    }

    pub(super) fn set_collapsed(&mut self, collapsed: bool) {
        let target = if collapsed { 0.0 } else { 1.0 };
        if (self.drawer_open.to - target).abs() > 1e-4 {
            self.drawer_open.retarget(target);
        }
    }

    #[must_use]
    pub(super) fn drawer_open_progress(&self) -> f32 {
        self.drawer_open.x.clamp(0.0, 1.0)
    }

    #[must_use]
    pub(super) fn is_drawer_animating(&self) -> bool {
        self.drawer_open.is_moving()
    }

    #[must_use]
    pub(super) fn is_list_animating(&self) -> bool {
        self.surfaces.is_animating() || self.groups.is_animating()
    }

    #[must_use]
    pub(super) fn is_animating(&self) -> bool {
        self.is_drawer_animating() || self.is_list_animating()
    }

    pub(super) fn snap_drawer(&mut self, collapsed: bool) -> bool {
        let target = if collapsed { 0.0 } else { 1.0 };
        let changed = self.drawer_open.is_moving() || (self.drawer_open.x - target).abs() > 1e-4;
        self.drawer_open = SpringValue::rest(target);
        changed
    }

    pub(super) fn snap_lists(&mut self) -> bool {
        let a = self.surfaces.snap();
        let b = self.groups.snap();
        a || b
    }

    pub(super) fn snap_all(&mut self, collapsed: bool) -> bool {
        let d = self.snap_drawer(collapsed);
        let l = self.snap_lists();
        d || l
    }

    pub(super) fn step(&mut self, dt_secs: f32) -> (bool, bool) {
        if dt_secs <= 0.0 || !dt_secs.is_finite() {
            return (false, self.is_animating());
        }
        let mut changed = false;
        let mut still_animating = false;

        if self.drawer_open.is_moving() {
            let prev_x = self.drawer_open.x;
            let spring = if self.drawer_open.to < 0.5 {
                GLIDE.exit
            } else {
                GLIDE.enter
            };
            let moving = self.drawer_open.advance(spring, dt_secs, PROGRESS_EPS);
            if (self.drawer_open.x - prev_x).abs() > 1e-6 || !moving {
                changed = true;
            }
            still_animating |= moving;
            if !moving && self.drawer_open.to < 0.5 {
                // Once collapsed to rest, clear any lingering list ghosts inside the hidden drawer.
                changed |= self.snap_lists();
            }
        }

        if self.drawer_open.x > DRAWER_TAB_HANDOFF || self.drawer_open.to >= 0.5 {
            let (s_changed, s_anim) = self.surfaces.step(dt_secs);
            let (g_changed, g_anim) = self.groups.step(dt_secs);
            changed |= s_changed || g_changed;
            still_animating |= s_anim || g_anim;
        }

        (changed, still_animating)
    }

    pub(super) fn reconcile_lists(&mut self, model: &mut DockSidebarModel, anim_enabled: bool) {
        self.surfaces.reconcile(
            &mut model.surfaces,
            anim_enabled,
            |s| s.window_id,
            |s, rev| s.reveal = rev,
        );
        self.groups.reconcile(
            &mut model.hidden_terminals,
            anim_enabled,
            group_row_key,
            |e, rev| e.reveal = rev,
        );
    }
}

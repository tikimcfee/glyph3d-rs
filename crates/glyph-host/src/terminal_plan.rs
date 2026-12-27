//! What Stage does with its terminal windows, decided from plain data: the directory's
//! [`Snapshot`], the open terminal windows, and the requests in flight. Nothing here touches a
//! socket or a window; `app/terminals.rs` applies the [`Step`]s.
//!
//! The rules:
//! - A window belongs to one terminal (`target`, `id`) for its whole life.
//! - While its namespace is down a window waits in place, saying why. When the namespace is live
//!   again it reattaches if termd still lists its terminal, and goes away if not. (A window
//!   also leaves when the user closes it, and when its attached terminal exits:
//!   `providers/terminal.rs` unregisters it.)
//! - A window whose spawn could not run (termd down or missing) spawns again, once per
//!   snapshot change, when its namespace is live; once attached it is like any other.
//! - At boot, the first answer about the local namespace decides: live, it adopts what
//!   [`select_boot_terminals`] picks; down, it spawns the initial shell, which starts termd.
//!   When a saved layout reopened waiting windows at boot and the user closes every waiting
//!   saved window whose terminal is still live before the daemon answers, those terminals
//!   intentionally stay closed (no fallback `SpawnInitial`).
//!   When the saved layout reopened windows from other groups, the boot also waits for those
//!   groups to answer, and wants no initial shell if one of the windows shows its terminal.
//! - A local terminal Stage has not seen before (not in the last live list, nor in the one the
//!   state file kept) opens a window, whoever made it and whatever its id. One Stage has seen
//!   and that has no window was hidden by the user: it stays in the group list without one.
//! - The dock lists groups: the one Stage started in first, then every other group whose daemon
//!   is running, each with its terminals. A group whose daemon ended leaves the list.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use glyph_wm::SurfaceId;
use term_session::{NsState, Snapshot, Target, TermInfo, Ticket};

use crate::kill_arm::ArmedKillTarget;
use crate::providers::terminal::select_boot_terminals;

/// One open terminal window, as the plan sees it.
#[derive(Clone, Copy, Debug)]
pub struct WindowView<'a> {
    pub surface: SurfaceId,
    pub target: &'a Target,
    pub id: &'a str,
    pub live: bool,
    /// What the window says while it waits.
    pub waiting_why: Option<&'a str>,
    /// A spawn or attach for it is under way.
    pub in_flight: bool,
    /// The snapshot version its last attach or spawn was asked at.
    pub tried_at: Option<u64>,
    /// It has never attached and knows how to spawn its terminal.
    pub unborn: bool,
    /// The snapshot version at which its group last went live (`None`: not since Stage began).
    pub live_since: Option<u64>,
}

/// What to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    /// Attach the window's terminal to it.
    Attach { surface: SurfaceId },
    /// Spawn the window's terminal again: its first spawn could not run.
    Respawn { surface: SurfaceId },
    /// Keep waiting, now saying `why`.
    Wait { surface: SurfaceId, why: String },
    /// Close the window: its namespace is live and its terminal is gone.
    Drop { surface: SurfaceId },
    /// Open a window for local terminal `id` and attach it.
    /// `new`: made since Stage last looked, not adopted at boot.
    Open { id: String, new: bool },
    /// Spawn the initial shell in the local namespace.
    SpawnInitial,
}

/// The boot decision still to make: the saved terminal ids for this namespace (`None`: no saved
/// layout).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BootPending {
    pub saved: Option<HashSet<String>>,
    /// The initial shell is decided: asked for because the namespace was down (it also starts
    /// termd), or not wanted because windows restored from other groups show their terminals.
    pub shell_decided: bool,
    /// The saved layout reopened windows from other groups, not all of whose groups have
    /// answered yet: the initial shell waits for them.
    pub saved_elsewhere: bool,
}

/// The steps for this snapshot. `boot` is taken once the local namespace has answered.
/// `known_local` holds the local ids seen in the last live list, or kept by the state file
/// (`None`: neither yet); terminals new since then get a window.
#[must_use]
pub fn plan(
    snapshot: &Snapshot,
    local: &Target,
    windows: &[WindowView<'_>],
    boot: &mut Option<BootPending>,
    known_local: Option<&HashSet<String>>,
) -> Vec<Step> {
    let mut steps = Vec::new();
    let local_state = snapshot.namespaces.get(local);
    let local_busy = windows
        .iter()
        .any(|w| w.target == local && (w.live || w.in_flight));
    let has_local_window = |id: &str| windows.iter().any(|w| w.target == local && w.id == id);

    let mut opens: Vec<String> = Vec::new();
    let mut spawn_initial = false;
    // Windows restored from other groups decide once every group shown has answered: as soon as
    // any restored window shows its terminal, Stage has something to show and wants no initial
    // shell (even if that daemon flaps down before every remaining group answers).
    if let Some(pending) = boot.as_mut().filter(|p| p.saved_elsewhere) {
        let state = |w: &WindowView<'_>| snapshot.namespaces.get(w.target);
        let answered =
            |w: &WindowView<'_>| matches!(state(w), Some(NsState::Live(_) | NsState::Down(_)));
        pending.shell_decided |= windows.iter().any(|w| {
            w.live
                || w.in_flight
                || matches!(state(w), Some(NsState::Live(terms)) if terms.iter().any(|t| t.id == w.id))
        });
        if windows.iter().all(answered) {
            pending.saved_elsewhere = false;
        }
    }
    // The boot decision waits for a live list: a down namespace only asks for the daemon,
    // through the initial shell, once.
    let mut boot_saved_local: Option<HashSet<String>> = None;
    match (boot.as_mut(), local_state) {
        (Some(pending), Some(NsState::Live(terms))) => {
            let ids: Vec<String> = terms.iter().map(|t| t.id.clone()).collect();
            let picked = select_boot_terminals(&ids, pending.saved.as_ref());
            if pending.saved.is_none() {
                // First boot with no saved layout: open a window for every live terminal.
                opens.extend(picked.adopt_ids.iter().cloned());
            } else {
                // Saved layout: Stage already created waiting windows for saved terminals at boot
                // (which attach below). Any saved id absent from `windows` was closed by the user
                // while waiting and stays closed rather than being re-opened. Intentionally, if
                // the user closed every waiting saved window whose terminal is still live before
                // the daemon answered, `picked.adopt_ids` is non-empty so `picked.spawn_initial`
                // stays false and Stage emits no fallback `SpawnInitial`: what the user closed
                // stays closed.
                boot_saved_local = pending.saved.clone();
            }
            let adopted_local = if pending.saved.is_none() {
                !picked.adopt_ids.is_empty()
            } else {
                picked.adopt_ids.iter().any(|id| has_local_window(id))
            };
            if pending.saved_elsewhere {
                if adopted_local {
                    // Stage already adopted a local terminal; do not spawn an initial shell later
                    // even if the local daemon flaps down before other groups answer.
                    pending.shell_decided = true;
                    pending.saved = Some(HashSet::new());
                } else if !picked.adopt_ids.is_empty() || pending.saved.is_none() {
                    // Adopted once; later passes wait for the other groups to answer.
                    pending.saved = Some(HashSet::new());
                }
                // When `picked.adopt_ids` is empty and `pending.saved` held dead saved ids, keep
                // `pending.saved` so `select_boot_terminals` still knows saved terminals existed
                // if all other groups also answer dead/empty (daemon-order confluence).
            } else {
                spawn_initial = picked.spawn_initial && !pending.shell_decided;
                *boot = None;
            }
        }
        (Some(pending), Some(NsState::Down(_)))
            if !pending.shell_decided && !pending.saved_elsewhere =>
        {
            spawn_initial = true;
            pending.shell_decided = true;
        }
        _ => {}
    }
    let adopted = opens.len();
    if let (Some(known), Some(NsState::Live(terms))) = (known_local, local_state) {
        for t in terms {
            let saved_local = boot_saved_local
                .as_ref()
                .is_some_and(|saved| saved.contains(&t.id));
            if !known.contains(&t.id) && !opens.contains(&t.id) && !saved_local {
                opens.push(t.id.clone());
            }
        }
    }
    let mut opens: Vec<(String, bool)> = opens
        .into_iter()
        .enumerate()
        .map(|(i, id)| (id, i >= adopted))
        .collect();
    opens.retain(|(id, _)| !has_local_window(id));
    if spawn_initial && !local_busy && opens.is_empty() {
        steps.push(Step::SpawnInitial);
    }
    steps.extend(opens.into_iter().map(|(id, new)| Step::Open { id, new }));

    for w in windows.iter().filter(|w| !w.live && !w.in_flight) {
        match snapshot.namespaces.get(w.target) {
            Some(NsState::Live(terms)) => {
                let fresh = w.tried_at.is_none_or(|v| v < snapshot.version);
                if terms.iter().any(|t| t.id == w.id) {
                    if fresh {
                        steps.push(Step::Attach { surface: w.surface });
                    }
                } else if w.unborn {
                    // A spawn that failed runs again only once its group has come back.
                    let back = w
                        .live_since
                        .is_some_and(|since| w.tried_at.is_none_or(|v| v < since));
                    if w.tried_at.is_none() || back {
                        steps.push(Step::Respawn { surface: w.surface });
                    }
                } else {
                    steps.push(Step::Drop { surface: w.surface });
                }
            }
            Some(NsState::Down(why)) if w.waiting_why != Some(why.as_str()) => {
                steps.push(Step::Wait {
                    surface: w.surface,
                    why: why.clone(),
                });
            }
            _ => {}
        }
    }
    steps
}

/// Updates the local ids Stage has seen from the local group's state: a live list replaces
/// them; a group that answered down has none, so whatever it lists later is new.
pub fn note_known_local(known: &mut Option<HashSet<String>>, local: Option<&NsState>) {
    match local {
        Some(NsState::Live(terms)) => *known = Some(terms.iter().map(|t| t.id.clone()).collect()),
        Some(NsState::Down(_)) => {
            known.get_or_insert_default();
        }
        Some(NsState::Connecting) | None => {}
    }
}

/// Records, for each group live in `next` but not in `prev`, that it went live at
/// `next.version`.
pub fn note_live(prev: &Snapshot, next: &Snapshot, live_since: &mut HashMap<Target, u64>) {
    for (target, state) in &next.namespaces {
        let was_live = matches!(prev.namespaces.get(target), Some(NsState::Live(_)));
        if matches!(state, NsState::Live(_)) && !was_live {
            live_since.insert(target.clone(), next.version);
        }
    }
}

/// Whether a two-step kill or stop stays armed after the snapshot changed: a terminal while
/// its group lists it; a group while it is live and has not restarted, however busy it is.
#[must_use]
pub fn arm_holds(
    arm: &ArmedKillTarget,
    snapshot: &Snapshot,
    live_since: &HashMap<Target, u64>,
) -> bool {
    match arm {
        ArmedKillTarget::Terminal(target, id) => matches!(
            snapshot.namespaces.get(target),
            Some(NsState::Live(terms)) if terms.iter().any(|t| &t.id == id)
        ),
        ArmedKillTarget::Group {
            target,
            live_since: armed_at,
            ..
        } => {
            matches!(snapshot.namespaces.get(target), Some(NsState::Live(_)))
                && live_since.get(target) == Some(armed_at)
        }
        ArmedKillTarget::Window(_) => true,
    }
}

/// Leaves out opening a window for a terminal this Stage spawned itself: if its window was
/// closed before termd listed it, it stays closed.
pub fn skip_asked(steps: &mut Vec<Step>, asked: &HashSet<String>) {
    steps.retain(|s| !matches!(s, Step::Open { id, .. } if asked.contains(id)));
}

/// Forgets the asked ids termd now lists: from here on the live list knows them.
pub fn settle_asked(asked: &mut HashSet<String>, listed: &[TermInfo]) {
    asked.retain(|id| !listed.iter().any(|t| &t.id == id));
}

/// Where a finished request goes: the window that asked, if it is still open. A request whose
/// window was closed meanwhile is discarded.
pub fn route_done(
    pending: &mut HashMap<Ticket, SurfaceId>,
    ticket: Ticket,
    is_open: impl Fn(SurfaceId) -> bool,
) -> Option<SurfaceId> {
    pending.remove(&ticket).filter(|&sid| is_open(sid))
}

/// What a group's header says about it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GroupState {
    /// Running, with this many terminals.
    Live(usize),
    /// Not answered yet.
    Connecting,
    /// Down, and why.
    Down(String),
}

/// One row of the dock's group list.
#[expect(
    clippy::large_enum_variant,
    reason = "transient dock row list; TermInfo carries label alongside metadata"
)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GroupRow {
    /// A group's header.
    Group {
        target: Target,
        state: GroupState,
        folded: bool,
    },
    /// One terminal of the group above, by `id`; `info` when its group lists it, `open` when it
    /// has a window.
    Terminal {
        target: Target,
        id: String,
        info: Option<TermInfo>,
        open: bool,
    },
}

/// The dock's group list: `start` first, then every other group in the snapshot or with a
/// window open, each header followed by its terminals by id: the ones its group lists and the
/// ones with a window (listed or not: its group may be down, connecting, or not list it yet).
/// A folded group keeps its count and omits its terminals. A group not yet answered says connecting;
/// one down says why in its header, and is left out unless it is `start` or a window is open
/// in it (a group that ended leaves the list).
#[must_use]
pub fn group_rows(
    snapshot: &Snapshot,
    start: &Target,
    open: &HashSet<(Target, String)>,
    folded: &HashSet<Target>,
) -> Vec<GroupRow> {
    let mut rows = Vec::new();
    let mut seen: HashSet<&Target> = HashSet::new();
    let open_groups: BTreeSet<&Target> = open.iter().map(|(t, _)| t).collect();
    let groups = std::iter::once(start)
        .chain(snapshot.namespaces.keys())
        .chain(open_groups);
    for target in groups {
        if !seen.insert(target) {
            continue;
        }
        let down_unused = target != start
            && matches!(snapshot.namespaces.get(target), Some(NsState::Down(_)))
            && !open.iter().any(|(t, _)| t == target);
        if down_unused {
            continue;
        }
        let is_folded = folded.contains(target);
        let (terms, state): (&[TermInfo], GroupState) = match snapshot.namespaces.get(target) {
            Some(NsState::Live(terms)) => (terms, GroupState::Live(terms.len())),
            Some(NsState::Down(why)) => (&[], GroupState::Down(why.clone())),
            Some(NsState::Connecting) | None => (&[], GroupState::Connecting),
        };
        rows.push(GroupRow::Group {
            target: target.clone(),
            state,
            folded: is_folded,
        });
        let mut ids: BTreeMap<&str, Option<&TermInfo>> =
            terms.iter().map(|t| (t.id.as_str(), Some(t))).collect();
        for (_, id) in open.iter().filter(|(t, _)| t == target) {
            ids.entry(id.as_str()).or_insert(None);
        }
        if !is_folded {
            for (id, info) in ids {
                let is_open = open.contains(&(target.clone(), id.to_owned()));
                rows.push(GroupRow::Terminal {
                    target: target.clone(),
                    id: id.to_owned(),
                    info: info.cloned(),
                    open: is_open,
                });
            }
        }
    }
    rows
}

/// The groups to let go of: held by a window before, by none now, and not the start group (the
/// directory follows that one for Stage's whole life).
pub fn groups_let_go<'a>(
    before: &'a HashSet<Target>,
    now: &'a HashSet<Target>,
    local: &'a Target,
) -> impl Iterator<Item = &'a Target> + 'a {
    before
        .iter()
        .filter(move |t| !now.contains(*t) && *t != local)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_group_is_let_go_when_its_last_window_closes_but_never_the_start_group() {
        let local = Target::namespace("default");
        let other = Target::namespace("try");
        let before: HashSet<Target> = [local.clone(), other.clone()].into();
        let now: HashSet<Target> = HashSet::new();
        let gone: Vec<&Target> = groups_let_go(&before, &now, &local).collect();
        assert_eq!(gone, vec![&other]);
        let still: HashSet<Target> = [other.clone()].into();
        assert_eq!(groups_let_go(&before, &still, &local).count(), 0);
    }
    use std::collections::BTreeMap;
    use term_session::TermInfo;

    fn info(id: &str) -> TermInfo {
        serde_json::from_value(serde_json::json!({
            "id": id, "handle": 1, "pid": 2, "argv": [], "cwd": "/", "cols": 80, "rows": 24,
            "title": id, "alt": false, "seq": 0, "created_at": 0,
            "subscribers": { "own": 0, "attach": 0, "watch": 0 }
        }))
        .unwrap()
    }

    fn snap(version: u64, states: Vec<(&Target, NsState)>) -> Snapshot {
        Snapshot {
            version,
            namespaces: states
                .into_iter()
                .map(|(t, s)| (t.clone(), s))
                .collect::<BTreeMap<_, _>>(),
        }
    }

    fn live(ids: &[&str]) -> NsState {
        NsState::Live(ids.iter().map(|id| info(id)).collect())
    }

    fn waiting<'a>(
        sid: u64,
        target: &'a Target,
        id: &'a str,
        why: Option<&'a str>,
    ) -> WindowView<'a> {
        WindowView {
            surface: SurfaceId(sid),
            target,
            id,
            live: false,
            waiting_why: why,
            in_flight: false,
            tried_at: None,
            unborn: false,
            live_since: None,
        }
    }

    fn saved(ids: &[&str]) -> Option<BootPending> {
        Some(BootPending {
            saved: Some(ids.iter().map(|s| (*s).to_owned()).collect()),
            shell_decided: false,
            saved_elsewhere: false,
        })
    }

    #[test]
    fn termd_missing_at_start_spawns_the_initial_shell_once_and_saved_windows_wait() {
        let local = Target::namespace("ns");
        let windows = [waiting(1, &local, "t1", None)];
        let mut boot = saved(&["t1"]);
        // Still connecting: nothing yet.
        let s = snap(1, vec![(&local, NsState::Connecting)]);
        assert!(plan(&s, &local, &windows, &mut boot, None).is_empty());
        assert!(boot.is_some());
        // Down: the saved window says why; the initial shell starts termd.
        let s = snap(2, vec![(&local, NsState::Down("not running".into()))]);
        let steps = plan(&s, &local, &windows, &mut boot, None);
        assert_eq!(
            steps,
            vec![
                Step::SpawnInitial,
                Step::Wait {
                    surface: SurfaceId(1),
                    why: "not running".into()
                }
            ]
        );
        assert!(
            boot.as_ref().is_some_and(|b| b.shell_decided),
            "the daemon is asked for once; adopting waits for a live list"
        );
        let again = plan(&s, &local, &windows, &mut boot, None);
        assert!(!again.contains(&Step::SpawnInitial));
    }

    #[test]
    fn boot_live_adopts_saved_terminals_and_drops_the_gone() {
        let local = Target::namespace("ns");
        let windows = [
            waiting(1, &local, "t1", None),
            waiting(2, &local, "gone", None),
        ];
        let mut boot = saved(&["t1", "gone"]);
        let s = snap(3, vec![(&local, live(&["t1", "hidden"]))]);
        let steps = plan(&s, &local, &windows, &mut boot, None);
        assert_eq!(
            steps,
            vec![
                Step::Attach {
                    surface: SurfaceId(1)
                },
                Step::Drop {
                    surface: SurfaceId(2)
                }
            ]
        );
        // No saved layout: every live terminal gets a window.
        let mut fresh = Some(BootPending::default());
        let steps = plan(&s, &local, &[], &mut fresh, None);
        assert_eq!(
            steps,
            vec![
                Step::Open {
                    id: "hidden".into(),
                    new: false
                },
                Step::Open {
                    id: "t1".into(),
                    new: false
                }
            ]
        );
        // Live and empty with no layout: one initial shell.
        let mut fresh = Some(BootPending::default());
        let empty = snap(4, vec![(&local, live(&[]))]);
        assert_eq!(
            plan(&empty, &local, &[], &mut fresh, None),
            vec![Step::SpawnInitial]
        );
    }

    #[test]
    fn dying_and_returning_reattaches_in_place_and_a_terminal_gone_while_down_drops() {
        let local = Target::namespace("ns");
        let windows = [
            waiting(1, &local, "kept", Some("connection to g3d-termd lost")),
            waiting(
                2,
                &local,
                "ended-while-down",
                Some("connection to g3d-termd lost"),
            ),
        ];
        let mut boot = None;
        let down = snap(5, vec![(&local, NsState::Down("holder lost".into()))]);
        let steps = plan(&down, &local, &windows, &mut boot, None);
        assert_eq!(steps.len(), 2);
        assert!(steps
            .iter()
            .all(|s| matches!(s, Step::Wait { why, .. } if why == "holder lost")));

        let back = snap(6, vec![(&local, live(&["kept"]))]);
        assert_eq!(
            plan(&back, &local, &windows, &mut boot, None),
            vec![
                Step::Attach {
                    surface: SurfaceId(1)
                },
                Step::Drop {
                    surface: SurfaceId(2)
                }
            ]
        );
    }

    #[test]
    fn requests_in_flight_and_failed_attaches_are_not_repeated_until_the_snapshot_moves() {
        let local = Target::namespace("ns");
        let mut asked = waiting(1, &local, "t1", None);
        asked.in_flight = true;
        let mut failed = waiting(2, &local, "t2", Some("already_subscribed"));
        failed.tried_at = Some(7);
        let s = snap(7, vec![(&local, live(&["t1", "t2"]))]);
        let mut boot = None;
        assert!(plan(&s, &local, &[asked, failed], &mut boot, None).is_empty());
        let s = snap(8, vec![(&local, live(&["t1", "t2"]))]);
        assert_eq!(
            plan(&s, &local, &[asked, failed], &mut boot, None),
            vec![Step::Attach {
                surface: SurfaceId(2)
            }]
        );
        // A spawn in flight is not dropped for being absent from the list yet.
        let s = snap(9, vec![(&local, live(&[]))]);
        assert!(plan(&s, &local, &[asked], &mut boot, None).is_empty());
    }

    #[test]
    fn windows_closed_by_the_user_while_down_leave_late_tickets_with_nowhere_to_go() {
        let mut pending = HashMap::from([(Ticket(1), SurfaceId(10)), (Ticket(2), SurfaceId(11))]);
        let open = |sid: SurfaceId| sid == SurfaceId(11);
        assert_eq!(
            route_done(&mut pending, Ticket(1), open),
            None,
            "closed window"
        );
        assert_eq!(
            route_done(&mut pending, Ticket(2), open),
            Some(SurfaceId(11))
        );
        assert_eq!(
            route_done(&mut pending, Ticket(2), open),
            None,
            "taken once"
        );
        assert!(pending.is_empty());
        // A window the user closed is simply not in the plan's input, and its terminal was
        // listed before: nothing is asked for it.
        let local = Target::namespace("ns");
        let s = snap(10, vec![(&local, live(&["t1"]))]);
        let known: HashSet<String> = ["t1".to_owned()].into();
        assert!(plan(&s, &local, &[], &mut None, Some(&known)).is_empty());
    }

    fn opens(steps: &[Step]) -> Vec<&str> {
        steps
            .iter()
            .filter_map(|s| match s {
                Step::Open { id, .. } => Some(id.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_terminal_made_outside_stage_opens_whatever_its_id_and_a_hidden_one_stays_hidden() {
        let local = Target::namespace("ns");
        // "hid" was listed before and has no window: the user hid it.
        let known: HashSet<String> = ["open".to_owned(), "hid".to_owned()].into();
        let windows = [WindowView {
            live: true,
            ..waiting(1, &local, "open", None)
        }];
        let s = snap(
            11,
            vec![(&local, live(&["open", "hid", "release", "stage-2", "x"]))],
        );
        assert_eq!(
            opens(&plan(&s, &local, &windows, &mut None, Some(&known))),
            vec!["release", "stage-2", "x"]
        );
        // Before the first live list nothing counts as new.
        assert!(plan(&s, &local, &windows, &mut None, None).is_empty());
    }

    #[test]
    fn ten_made_while_away_all_open() {
        let local = Target::namespace("ns");
        let ids: Vec<String> = (0..10).map(|i| format!("away-{i}")).collect();
        let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        let known = HashSet::new();
        let s = snap(12, vec![(&local, live(&refs))]);
        assert_eq!(opens(&plan(&s, &local, &[], &mut None, Some(&known))), refs);
    }

    #[test]
    fn at_boot_the_state_files_known_ids_tell_new_from_hidden() {
        let local = Target::namespace("ns");
        let windows = [waiting(1, &local, "t1", None)];
        let s = snap(
            13,
            vec![(&local, live(&["t1", "hid", "made-while-closed"]))],
        );
        // The state file kept what Stage had seen: t1 (a window) and hid (hidden).
        let known: HashSet<String> = ["t1".to_owned(), "hid".to_owned()].into();
        let steps = plan(&s, &local, &windows, &mut saved(&["t1"]), Some(&known));
        assert_eq!(
            steps,
            vec![
                Step::Open {
                    id: "made-while-closed".into(),
                    new: true
                },
                Step::Attach {
                    surface: SurfaceId(1)
                }
            ]
        );
        // A state file from before kept nothing: unknown ids stay hidden that one time.
        let steps = plan(&s, &local, &windows, &mut saved(&["t1"]), None);
        assert_eq!(
            steps,
            vec![Step::Attach {
                surface: SurfaceId(1)
            }]
        );
        // All saved windows gone and a new terminal there: it opens instead of an initial shell.
        let s = snap(14, vec![(&local, live(&["made-while-closed"]))]);
        let steps = plan(&s, &local, &[], &mut saved(&["t1"]), Some(&known));
        assert_eq!(
            steps,
            vec![Step::Open {
                id: "made-while-closed".into(),
                new: true
            }]
        );
    }

    #[test]
    fn remote_windows_follow_their_own_namespace() {
        let local = Target::namespace("ns");
        let remote = Target::bus_stream("/run/bus/stream.sock", "box", "agents");
        let windows = [waiting(3, &remote, "lead", None)];
        let s = snap(
            12,
            vec![
                (&local, live(&[])),
                (&remote, NsState::Down("host_offline".into())),
            ],
        );
        assert_eq!(
            plan(&s, &local, &windows, &mut None, None),
            vec![Step::Wait {
                surface: SurfaceId(3),
                why: "host_offline".into()
            }]
        );
    }

    #[test]
    fn a_spawn_that_could_not_run_spawns_again_when_termd_appears() {
        let local = Target::namespace("ns");
        let mut first = waiting(1, &local, "stage-9-1", Some("g3d-termd not found"));
        first.unborn = true;
        first.tried_at = Some(2);
        first.live_since = Some(1);
        let mut boot = None;
        // Still down, same snapshot: nothing.
        let down = snap(
            2,
            vec![(&local, NsState::Down("g3d-termd not found".into()))],
        );
        assert!(plan(&down, &local, &[first], &mut boot, None).is_empty());
        // termd appears: the window spawns again, in place, instead of being dropped.
        let up = snap(3, vec![(&local, live(&[]))]);
        first.live_since = Some(3);
        assert_eq!(
            plan(&up, &local, &[first], &mut boot, None),
            vec![Step::Respawn {
                surface: SurfaceId(1)
            }]
        );
        // Asked at this version already: not again, and not on later changes while it stays
        // live (a bad command fails for good), only after the group comes back.
        first.tried_at = Some(3);
        assert!(plan(&up, &local, &[first], &mut boot, None).is_empty());
        let moved = snap(4, vec![(&local, live(&["other"]))]);
        assert!(plan(&moved, &local, &[first], &mut boot, None).is_empty());
        let mut since = HashMap::from([(local.clone(), 3)]);
        let down = snap(5, vec![(&local, NsState::Down("gone".into()))]);
        note_live(&moved, &down, &mut since);
        let back = snap(6, vec![(&local, live(&[]))]);
        note_live(&down, &back, &mut since);
        first.live_since = since.get(&local).copied();
        assert_eq!(
            plan(&back, &local, &[first], &mut boot, None),
            vec![Step::Respawn {
                surface: SurfaceId(1)
            }]
        );
    }

    #[test]
    fn a_first_down_asks_for_the_daemon_once_and_the_boot_waits_to_adopt() {
        let local = Target::namespace("ns");
        let mut boot = Some(BootPending::default());
        let down = snap(1, vec![(&local, NsState::Down("starting".into()))]);
        assert_eq!(
            plan(&down, &local, &[], &mut boot, None),
            vec![Step::SpawnInitial]
        );
        let mut shell = waiting(1, &local, "stage-1", None);
        shell.in_flight = true;
        assert!(plan(&down, &local, &[shell], &mut boot, None).is_empty());
        // A slow daemon was there all along: its terminals are adopted, no second shell.
        let up = snap(2, vec![(&local, live(&["old-a", "stage-1"]))]);
        assert_eq!(
            plan(&up, &local, &[shell], &mut boot, None),
            vec![Step::Open {
                id: "old-a".into(),
                new: false
            }]
        );
        assert!(boot.is_none());
    }

    fn headers(rows: &[GroupRow]) -> Vec<(String, GroupState)> {
        rows.iter()
            .filter_map(|r| match r {
                GroupRow::Group {
                    target: Target::Namespace(ns),
                    state,
                    ..
                } => Some((ns.clone(), state.clone())),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn the_group_list_puts_the_start_group_first_and_marks_open_terminals() {
        let start = Target::namespace("default");
        let a = Target::namespace("a-tests");
        let b = Target::namespace("b-agents");
        let s = snap(
            3,
            vec![
                (&start, live(&["s2", "s1"])),
                (&a, live(&["x"])),
                (&b, NsState::Down("daemon gone".into())),
            ],
        );
        let open = HashSet::from([
            (start.clone(), "s2".to_owned()),
            (b.clone(), "w".to_owned()),
        ]);
        let rows = group_rows(&s, &start, &open, &HashSet::new());
        assert_eq!(
            headers(&rows),
            vec![
                ("default".into(), GroupState::Live(2)),
                ("a-tests".into(), GroupState::Live(1)),
                ("b-agents".into(), GroupState::Down("daemon gone".into())),
            ]
        );
        let terms: Vec<(&str, bool)> = rows
            .iter()
            .filter_map(|r| match r {
                GroupRow::Terminal { id, open, .. } => Some((id.as_str(), *open)),
                _ => None,
            })
            .collect();
        assert_eq!(
            terms,
            vec![("s1", false), ("s2", true), ("x", false), ("w", true)]
        );
    }

    #[test]
    fn every_open_window_is_listed_under_its_group_whatever_its_state() {
        let start = Target::namespace("default");
        let down = Target::namespace("down");
        let unseen = Target::bus_stream("/run/bus/stream.sock", "box", "agents");
        let s = snap(
            2,
            vec![
                (&start, live(&["s1"])),
                (&down, NsState::Down("not running".into())),
            ],
        );
        let open = HashSet::from([
            (start.clone(), "starting".to_owned()),
            (down.clone(), "d1".to_owned()),
            (unseen.clone(), "r1".to_owned()),
        ]);
        // Unfolded groups list every open window even when the group is down or unseen.
        let rows = group_rows(&s, &start, &open, &HashSet::new());
        let terms: Vec<(&str, bool, bool)> = rows
            .iter()
            .filter_map(|r| match r {
                GroupRow::Terminal { id, info, open, .. } => {
                    Some((id.as_str(), info.is_some(), *open))
                }
                GroupRow::Group { .. } => None,
            })
            .collect();
        assert_eq!(
            terms,
            vec![
                ("s1", true, false),
                ("starting", false, true),
                ("d1", false, true),
                ("r1", false, true)
            ]
        );
    }

    #[test]
    fn a_folded_group_keeps_its_count_and_hides_its_terminals() {
        let start = Target::namespace("default");
        let a = Target::namespace("a");
        let s = snap(1, vec![(&start, live(&["s1"])), (&a, live(&["x", "y"]))]);
        let open = HashSet::from([(a.clone(), "x".to_owned())]);
        let rows = group_rows(&s, &start, &open, &HashSet::from([a.clone()]));
        assert_eq!(rows.len(), 3);
        assert!(matches!(
            &rows[2],
            GroupRow::Group {
                state: GroupState::Live(2),
                folded: true,
                ..
            }
        ));
    }

    #[test]
    fn a_down_group_leaves_the_list_unless_a_window_is_open_in_it() {
        let start = Target::namespace("default");
        let ended = Target::namespace("ended");
        let s = snap(2, vec![(&ended, NsState::Down("no daemon".into()))]);
        let rows = group_rows(&s, &start, &HashSet::new(), &HashSet::new());
        assert_eq!(headers(&rows).len(), 1);
        let open = HashSet::from([(ended.clone(), "t1".to_owned())]);
        let rows = group_rows(&s, &start, &open, &HashSet::new());
        assert_eq!(
            headers(&rows)[1],
            ("ended".into(), GroupState::Down("no daemon".into()))
        );
    }

    #[test]
    fn a_busy_group_stays_armed_until_it_ends_or_restarts() {
        let g = Target::namespace("busy");
        let arm = ArmedKillTarget::Group {
            target: g.clone(),
            live_since: 3,
            by: crate::kill_arm::ArmedBy::Ui,
        };
        let since = HashMap::from([(g.clone(), 3)]);
        // Terminals keep coming and going: still armed.
        for (v, ids) in [(4, vec!["a"]), (5, vec!["a", "b"]), (6, vec![])] {
            assert!(arm_holds(&arm, &snap(v, vec![(&g, live(&ids))]), &since));
        }
        // It ends: disarmed. It restarted in between: disarmed.
        let down = snap(7, vec![(&g, NsState::Down("gone".into()))]);
        assert!(!arm_holds(&arm, &down, &since));
        let restarted = HashMap::from([(g.clone(), 8)]);
        assert!(!arm_holds(
            &arm,
            &snap(8, vec![(&g, live(&[]))]),
            &restarted
        ));
        // A terminal arm holds only while its own group lists it.
        let other = Target::namespace("other");
        let t = ArmedKillTarget::Terminal(g.clone(), "a".into());
        let s = snap(9, vec![(&g, live(&[])), (&other, live(&["a"]))]);
        assert!(!arm_holds(&t, &s, &since));
    }

    #[test]
    fn a_window_closed_while_its_terminal_starts_stays_closed_even_at_first_boot() {
        let local = Target::namespace("ns");
        // First boot, no layout: the boot adopts every live terminal, the one Stage asked
        // for (whose window was closed meanwhile) included, unless it is skipped.
        let mut boot = Some(BootPending::default());
        let s = snap(2, vec![(&local, live(&["mine", "theirs"]))]);
        let mut steps = plan(&s, &local, &[], &mut boot, None);
        let mut asked = HashSet::from(["mine".to_owned()]);
        skip_asked(&mut steps, &asked);
        assert_eq!(opens(&steps), vec!["theirs"]);
        // Once listed it is known, and no longer asked.
        settle_asked(&mut asked, &[info("mine")]);
        assert!(asked.is_empty());
    }

    fn from_elsewhere() -> Option<BootPending> {
        Some(BootPending {
            saved: Some(HashSet::new()),
            saved_elsewhere: true,
            ..BootPending::default()
        })
    }

    #[test]
    fn a_layout_from_another_group_waits_for_it_and_needs_no_shell_when_it_shows() {
        let local = Target::namespace("default");
        let other = Target::namespace("rs-stage");
        let restored = [waiting(1, &other, "t1", None)];
        let mut boot = from_elsewhere();
        // The other group has not answered: no shell in the empty start group yet.
        let s = snap(2, vec![(&local, live(&[])), (&other, NsState::Connecting)]);
        assert!(plan(&s, &local, &restored, &mut boot, None).is_empty());
        assert!(boot.is_some());
        // It answers with the window's terminal: the window attaches, no shell, the boot ends.
        let s = snap(3, vec![(&local, live(&[])), (&other, live(&["t1"]))]);
        assert_eq!(
            plan(&s, &local, &restored, &mut boot, None),
            vec![Step::Attach {
                surface: SurfaceId(1)
            }]
        );
        assert!(boot.is_none(), "nothing is left to decide");
        // Hours later the last window closes: no shell comes out of nowhere.
        assert!(plan(&s, &local, &[], &mut boot, None).is_empty());
        // Nothing to wait for: one opens.
        let mut boot = from_elsewhere();
        let s = snap(4, vec![(&local, live(&[]))]);
        assert_eq!(
            plan(&s, &local, &[], &mut boot, None),
            vec![Step::SpawnInitial]
        );
    }

    #[test]
    fn a_layout_from_another_group_with_both_groups_down_still_gets_a_shell() {
        let local = Target::namespace("default");
        let other = Target::namespace("rs-stage");
        let restored = [waiting(1, &other, "t1", None)];
        let mut boot = from_elsewhere();
        let s = snap(
            2,
            vec![
                (&local, NsState::Down("not running".into())),
                (&other, NsState::Down("not running".into())),
            ],
        );
        let steps = plan(&s, &local, &restored, &mut boot, None);
        assert_eq!(steps[0], Step::SpawnInitial, "{steps:?}");
    }

    #[test]
    fn with_the_start_group_down_its_first_terminal_later_is_new() {
        let local = Target::namespace("default");
        let other = Target::namespace("rs-stage");
        let restored = [WindowView {
            live: true,
            ..waiting(1, &other, "t1", None)
        }];
        let mut boot = from_elsewhere();
        let mut known = None;
        // The restored window shows; the start group is down: no shell.
        let down = snap(
            2,
            vec![
                (&local, NsState::Down("not running".into())),
                (&other, live(&["t1"])),
            ],
        );
        assert!(plan(&down, &local, &restored, &mut boot, known.as_ref()).is_empty());
        note_known_local(&mut known, down.namespaces.get(&local));
        // Something starts the group with a terminal of its own: it opens.
        let up = snap(
            3,
            vec![(&local, live(&["stage-1"])), (&other, live(&["t1"]))],
        );
        assert_eq!(
            opens(&plan(&up, &local, &restored, &mut boot, known.as_ref())),
            vec!["stage-1"]
        );
        assert!(boot.is_none());
    }

    #[test]
    fn the_start_group_is_listed_even_before_it_answers() {
        let start = Target::namespace("default");
        let other = Target::namespace("other");
        let s = snap(2, vec![(&other, NsState::Connecting)]);
        let rows = group_rows(&s, &start, &HashSet::new(), &HashSet::new());
        assert_eq!(
            headers(&rows),
            vec![
                ("default".into(), GroupState::Connecting),
                ("other".into(), GroupState::Connecting),
            ]
        );
    }
}

#[cfg(test)]
mod verify_restore;

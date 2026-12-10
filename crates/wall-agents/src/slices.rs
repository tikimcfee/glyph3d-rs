//! Which fleet view slices the feed wants (`desired_slices`), what each Fleet tab needs
//! (`fleet_tab_slice`), and the bookkeeping of what has loaded.

use agent_manager_core::Slice;
use agent_wire::{is_all_slices, CAP_PRACTICE, CAP_ROSTER};
use wall_core::fleet::FleetTab;

use super::worker::WorkerState;

pub(super) fn fleet_tab_slice(tab: FleetTab) -> Option<Slice> {
    match tab {
        FleetTab::Tasks | FleetTab::Decisions => None,
        FleetTab::Sessions => Some(Slice::Sessions),
        FleetTab::Friction => Some(Slice::Friction),
        FleetTab::Practice => Some(Slice::Practice),
        FleetTab::History => Some(Slice::History),
        FleetTab::Data => Some(Slice::Data),
        FleetTab::Usage => Some(Slice::Usage),
    }
}

impl WorkerState {
    pub(super) fn desired_slices(&self) -> Vec<Slice> {
        let mut slices = vec![Slice::Agents];
        // The rosters, for the menus' new agent, from a bus that serves them (an older one
        // couldn't parse the slice).
        if self.bus_offers(CAP_ROSTER) == Some(true) {
            slices.push(Slice::Roster);
        }
        if self.active_want_sessions || self.active_tab_slice == Some(Slice::Sessions) {
            slices.push(Slice::Sessions);
        }
        if self.active_want_work {
            slices.push(Slice::Tasks);
            slices.push(Slice::Decisions);
        }
        if let Some(tab_slice) = self.active_tab_slice {
            // An older bus can't parse a slice it doesn't offer.
            if tab_slice == Slice::Practice && self.bus_offers(CAP_PRACTICE) != Some(true) {
                return slices;
            }
            if !slices.contains(&tab_slice) {
                slices.push(tab_slice);
            }
        }
        slices
    }

    /// Whether the connected bus's `hello` offers `cap` (`None` while no bus is up).
    pub(super) fn bus_offers(&self, cap: &str) -> Option<bool> {
        self.hello
            .as_ref()
            .map(|h| h.capabilities.iter().any(|c| c == cap))
    }

    pub(super) fn record_loaded_slices(&mut self, slices: &[Slice]) {
        if is_all_slices(slices) {
            for s in Slice::ALL {
                self.loaded_slices.insert(s);
            }
        } else {
            for &s in slices {
                self.loaded_slices.insert(s);
            }
        }
    }
}

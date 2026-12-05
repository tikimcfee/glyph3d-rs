//! Which `agent manage view` slices the feed wants (`desired_slices`), what each Fleet
//! tab needs (`fleet_tab_slice`), and the bookkeeping of what has loaded.

use agent_feed::{is_all_slices, ModelEffect, Slice};
use wall_core::fleet::FleetTab;

use super::worker::WorkerState;

pub(super) fn fleet_tab_slice(tab: FleetTab) -> Option<Slice> {
    match tab {
        FleetTab::Tasks | FleetTab::Decisions => None,
        FleetTab::Sessions => Some(Slice::Sessions),
        FleetTab::Friction => Some(Slice::Friction),
        FleetTab::History => Some(Slice::History),
        FleetTab::Data => Some(Slice::Data),
        FleetTab::Usage => Some(Slice::Usage),
    }
}

impl WorkerState {
    pub(super) fn desired_slices(&self) -> Vec<Slice> {
        let mut slices = vec![Slice::Agents];
        if self.active_want_sessions || self.active_tab_slice == Some(Slice::Sessions) {
            slices.push(Slice::Sessions);
        }
        if self.active_want_work {
            slices.push(Slice::Tasks);
            slices.push(Slice::Decisions);
        }
        if let Some(tab_slice) = self.active_tab_slice {
            if !slices.contains(&tab_slice) {
                slices.push(tab_slice);
            }
        }
        slices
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

    pub(super) fn merge_missing_refresh(effect: ModelEffect, missing: Vec<Slice>) -> ModelEffect {
        if missing.is_empty() {
            return effect;
        }
        match effect {
            ModelEffect::None => ModelEffect::Refresh {
                slices: missing,
                fresh: false,
            },
            ModelEffect::Refresh { mut slices, fresh } => {
                if !is_all_slices(&slices) {
                    for s in missing {
                        if !slices.contains(&s) {
                            slices.push(s);
                        }
                    }
                }
                ModelEffect::Refresh { slices, fresh }
            }
            ModelEffect::Batch(mut items) => {
                let mut merged = false;
                for item in &mut items {
                    if let ModelEffect::Refresh { slices, .. } = item {
                        if !is_all_slices(slices) {
                            for &s in &missing {
                                if !slices.contains(&s) {
                                    slices.push(s);
                                }
                            }
                        }
                        merged = true;
                        break;
                    }
                }
                if !merged {
                    items.push(ModelEffect::Refresh {
                        slices: missing,
                        fresh: false,
                    });
                }
                ModelEffect::Batch(items)
            }
            other => ModelEffect::combine(
                other,
                ModelEffect::Refresh {
                    slices: missing,
                    fresh: false,
                },
            ),
        }
    }
}

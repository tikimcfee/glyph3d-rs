//! Fail-first counterfactual mutation gate ("a check you have never seen fail proves nothing").
//!
//! Adapted from `anomalyco/blood` (`pkg/verify/break_gate.blood`, MIT License — see `NOTICE`).
//!
//! Run a spec against deliberately broken mutants and pass the resulting [`Proof`]s into
//! [`breaks`] / [`assert_all_break`]. Any non-[`Proof::Violated`] verdict (`Proved`, `Bounded`,
//! `Sampled`, `Unknown`) counts as [`BreakVerdict::Survived`].

use crate::model::{FailureId, FailureKind, Proof, ProofStats};
use crate::tape::decode_token;

/// Which non-violated verdict a surviving mutant escaped with.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum SurvivedKind {
    Proved,
    Bounded,
    Sampled,
    Unknown,
}

impl SurvivedKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Proved => "proved",
            Self::Bounded => "bounded",
            Self::Sampled => "sampled",
            Self::Unknown => "unknown",
        }
    }
}

/// Optional filters pinning which `FailureId::op` and/or `FailureKind` a mutant must trip so a
/// mutant cannot pass by accidentally breaking an unrelated check.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BreakOptions {
    pub op: Option<String>,
    pub kind: Option<FailureKind>,
}

impl BreakOptions {
    /// Pin expected `FailureId::op`.
    #[must_use]
    pub fn op(mut self, op: impl Into<String>) -> Self {
        self.op = Some(op.into());
        self
    }

    /// Pin expected [`FailureKind`].
    #[must_use]
    pub fn kind(mut self, kind: FailureKind) -> Self {
        self.kind = Some(kind);
        self
    }
}

/// Outcome of one fail-first mutation check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BreakVerdict {
    Caught {
        mutant: String,
        id: FailureId,
        token: Option<String>,
        detail: String,
    },
    WrongFailure {
        mutant: String,
        id: FailureId,
        token: Option<String>,
        why: String,
    },
    Survived {
        mutant: String,
        kind: SurvivedKind,
        why: String,
    },
}

impl BreakVerdict {
    #[must_use]
    pub const fn is_caught(&self) -> bool {
        matches!(self, Self::Caught { .. })
    }

    /// Panic unless `self` is [`Self::Caught`].
    pub fn assert_caught(&self) {
        if !self.is_caught() {
            panic!("{}", self.render());
        }
    }

    /// Render a compact diagnostic line (plus `replay token:` when a valid non-empty-suite `bt1_`
    /// witness token is attached).
    #[must_use]
    pub fn render(&self) -> String {
        match self {
            Self::Caught {
                mutant,
                id,
                token,
                detail,
            } => with_replay_line(
                format!("CAUGHT {mutant} -> {}: {detail}\n", id.text()),
                token.as_deref(),
            ),
            Self::WrongFailure { why, token, .. } => {
                with_replay_line(format!("WRONG_FAILURE {why}\n"), token.as_deref())
            }
            Self::Survived { why, .. } => format!("SURVIVED {why}\n"),
        }
    }
}

fn with_replay_line(mut line: String, token: Option<&str>) -> String {
    if let Some(tok) = token {
        if let Ok(rp) = decode_token(tok) {
            if !rp.suite.is_empty() {
                line.push_str(&format!("  replay token: {tok}\n"));
            }
        }
    }
    line
}

/// Check that `mutant` broke the specification (`Proof::Violated`), optionally pinning `op` and
/// `kind` via [`BreakOptions`].
#[must_use]
pub fn breaks<A>(mutant: &str, proof: &Proof<A>, options: BreakOptions) -> BreakVerdict {
    match proof {
        Proof::Violated {
            id,
            witness,
            detail,
            ..
        } => {
            let op_ok = options.op.as_deref().is_none_or(|want| id.op == want);
            let kind_ok = options.kind.as_ref().is_none_or(|want| &id.kind == want);
            let token = witness.token().map(str::to_owned);
            if op_ok && kind_ok {
                BreakVerdict::Caught {
                    mutant: mutant.to_owned(),
                    id: id.clone(),
                    token,
                    detail: detail.clone(),
                }
            } else {
                let want_o = options.op.as_deref().unwrap_or("*");
                let want_k = options
                    .kind
                    .as_ref()
                    .map_or_else(|| "*".to_owned(), FailureKind::text);
                let why = format!(
                    "{mutant} tripped {} {}, expected {want_o} {want_k}",
                    id.op,
                    id.kind.text()
                );
                BreakVerdict::WrongFailure {
                    mutant: mutant.to_owned(),
                    id: id.clone(),
                    token,
                    why,
                }
            }
        }
        Proof::Proved { stats } => {
            let summary = match stats {
                ProofStats::Graph { states, edges, .. } => format!("{states} states, {edges} edges"),
                ProofStats::Linear {
                    calls,
                    configs,
                    keys,
                } => format!("{calls} calls, {configs} configs, {keys} keys"),
            };
            BreakVerdict::Survived {
                mutant: mutant.to_owned(),
                kind: SurvivedKind::Proved,
                why: format!(
                    "{mutant} survived (proved {summary}): a check you have never seen fail proves nothing"
                ),
            }
        }
        Proof::Bounded { states, reason, .. } => BreakVerdict::Survived {
            mutant: mutant.to_owned(),
            kind: SurvivedKind::Bounded,
            why: format!(
                "{mutant} survived (bounded at {states} states: {}): a check you have never seen fail proves nothing",
                reason.as_str()
            ),
        },
        Proof::Sampled { accepted, rejected } => BreakVerdict::Survived {
            mutant: mutant.to_owned(),
            kind: SurvivedKind::Sampled,
            why: format!(
                "{mutant} survived ({accepted} accepted, {rejected} rejected): a check you have never seen fail proves nothing"
            ),
        },
        Proof::Unknown { reason, detail } => BreakVerdict::Survived {
            mutant: mutant.to_owned(),
            kind: SurvivedKind::Unknown,
            why: format!(
                "{mutant} undecided ({}: {detail}): a check you have never seen fail proves nothing",
                reason.as_str()
            ),
        },
    }
}

/// Fold a batch of mutation verdicts: `Ok(count)` only when non-empty and every mutant was
/// [`BreakVerdict::Caught`].
pub fn all_break(checks: &[BreakVerdict]) -> Result<usize, String> {
    if checks.is_empty() {
        return Err(
            "no mutants checked: a check you have never seen fail proves nothing".to_owned(),
        );
    }
    for v in checks {
        match v {
            BreakVerdict::Caught { .. } => {}
            BreakVerdict::WrongFailure { why, .. } | BreakVerdict::Survived { why, .. } => {
                return Err(why.clone());
            }
        }
    }
    Ok(checks.len())
}

/// Panic unless every mutant in `checks` was caught as expected.
pub fn assert_all_break(checks: &[BreakVerdict]) {
    if let Err(why) = all_break(checks) {
        panic!("mutation gate failed: {why}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Witness;

    #[test]
    fn break_gate_distinguishes_caught_wrong_failure_and_survived() {
        let viol: Proof<()> = Proof::Violated {
            id: FailureId::in_suite("s", "state", FailureKind::Deadlock),
            detail: "stuck".to_owned(),
            witness: Witness::Trace {
                steps: vec![],
                root: None,
            },
            secondary: vec![],
        };
        assert!(breaks(
            "m1",
            &viol,
            BreakOptions::default()
                .op("state")
                .kind(FailureKind::Deadlock)
        )
        .is_caught());

        assert!(matches!(
            breaks(
                "m2",
                &viol,
                BreakOptions::default().kind(FailureKind::Liveness)
            ),
            BreakVerdict::WrongFailure { .. }
        ));

        let ok: Proof<()> = Proof::Sampled {
            accepted: 100,
            rejected: 0,
        };
        assert!(matches!(
            breaks("m3", &ok, BreakOptions::default()),
            BreakVerdict::Survived {
                kind: SurvivedKind::Sampled,
                ..
            }
        ));

        let proved: Proof<()> = Proof::Proved {
            stats: ProofStats::Graph {
                states: 1,
                edges: 1,
                depth: 0,
                folded: 0,
                sccs: 0,
                fair: 0,
            },
        };
        assert!(matches!(
            breaks("m4", &proved, BreakOptions::default()),
            BreakVerdict::Survived {
                kind: SurvivedKind::Proved,
                ..
            }
        ));

        let bounded: Proof<()> = Proof::Bounded {
            states: 1,
            edges: 1,
            depth: 1,
            reason: crate::model::StopReason::MaxStates,
        };
        assert!(matches!(
            breaks("m5", &bounded, BreakOptions::default()),
            BreakVerdict::Survived {
                kind: SurvivedKind::Bounded,
                ..
            }
        ));

        let unknown: Proof<()> = Proof::Unknown {
            reason: crate::model::UnknownReason::NoTrials,
            detail: "zero trials".to_owned(),
        };
        assert!(matches!(
            breaks("m6", &unknown, BreakOptions::default()),
            BreakVerdict::Survived {
                kind: SurvivedKind::Unknown,
                ..
            }
        ));
        assert!(all_break(&[]).is_err());
    }
}

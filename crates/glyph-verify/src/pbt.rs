//! Single-closure property testing ([`property`] / [`check`]), differential oracle comparison
//! ([`compare`] / [`check_compare`]), and Antithesis reachability simulations ([`simulate`] /
//! [`replay_simulate`]) backed by [`Tape`], `bt1_` replay tokens, and [`ShrinkCursor`].
//!
//! Adapted from `anomalyco/blood` (`pkg/verify/{pbt,compare,run}.blood`, MIT License — see
//! `NOTICE`).

use std::fmt;

use crate::model::{
    resolve_suite, FailureId, FailureKind, Proof, TapeWitness, UnknownReason, Witness,
};
use crate::reach::ReachTracker;
use crate::shrink::ShrinkCursor;
use crate::tape::{decode_token, encode_token, Rng, Tape};

/// Configuration for [`check`], [`property`], [`check_compare`], [`compare`], and [`simulate`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrialOptions {
    pub name: String,
    pub seed: u64,
    pub trials: u64,
    pub shrink_replays: u64,
    /// Optional saved `bt1_` token to replay strictly instead of searching.
    pub replay: String,
    /// Saved `bt1_` regression tokens replayed strictly before random trials.
    pub regress: Vec<String>,
}

impl Default for TrialOptions {
    fn default() -> Self {
        Self {
            name: String::new(),
            seed: 0,
            trials: 100,
            shrink_replays: 512,
            replay: String::new(),
            regress: Vec::new(),
        }
    }
}

fn trial_tape(seed: u64, attempt: u64) -> Tape {
    if attempt == 0 {
        Tape::zeros()
    } else {
        // Mix `(seed, attempt)` through SplitMix64 avalanche before seeding the trial's `Rng` so
        // consecutive trials draw from independent streams rather than sliding along
        // `Rng::next_u64()`'s `+0x9e37_79b9_7f4a_7c15` progression shifted by one draw.
        let mut mix = Rng::seeded(seed.wrapping_add(attempt.wrapping_mul(0x9e37_79b9_7f4a_7c15)));
        Tape::fresh_biased(mix.next_u64())
    }
}

fn shrink_tape_witness(
    suite: &str,
    attempt: u64,
    seed: u64,
    failing_tape: &Tape,
    shrink_replays: u64,
    mut still_fails: impl FnMut(&mut Tape) -> bool,
) -> TapeWitness {
    let mut cur = ShrinkCursor::new(failing_tape, shrink_replays);
    while let Some(mut cand) = cur.next_candidate() {
        let failed = still_fails(&mut cand);
        if failed && !cand.is_rejected() && cand.drift().is_none() && !cand.draw_limit_triggered() {
            cur.record_tape(&cand);
        } else {
            cur.record_reject();
        }
    }
    let best = cur.best_draws().to_vec();
    let stats = cur.stats();

    // Final traced replay to capture `Tape::show` notes cleanly.
    let mut traced = Tape::replaying_strict(best.clone());
    traced.set_tracing(true);
    let _ = still_fails(&mut traced);
    let notes = traced
        .notes()
        .iter()
        .map(|n| (n.name.clone(), n.value.clone()))
        .collect();
    let token = encode_token(suite, &best);

    TapeWitness {
        attempt,
        seed,
        draws: best,
        token,
        shrink_steps: stats.steps,
        shrink_accepted: stats.accepted,
        shrink_exhausted: stats.exhausted,
        notes,
    }
}

fn replay_one_token<A>(
    suite: &str,
    tok: &str,
    op: &str,
    kind: FailureKind,
    mut pred: impl FnMut(&mut Tape) -> Result<(), String>,
) -> Option<Proof<A>> {
    let decoded = match decode_token(tok) {
        Ok(rp) => rp,
        Err(err) => {
            return Some(Proof::Unknown {
                reason: UnknownReason::DriftedReplay,
                detail: format!("{suite}: invalid replay token: {err}"),
            });
        }
    };
    if !decoded.suite.is_empty() && decoded.suite != suite {
        return Some(Proof::Unknown {
            reason: UnknownReason::DriftedReplay,
            detail: format!(
                "{suite}: replay token belongs to suite '{}', not '{suite}'",
                decoded.suite
            ),
        });
    }
    let mut tape = Tape::replaying_strict(decoded.draws.clone());
    tape.set_tracing(true);
    let outcome = pred(&mut tape);
    if let Some(drift) = tape.check_exact() {
        return Some(Proof::Unknown {
            reason: UnknownReason::DriftedReplay,
            detail: format!("{suite}: replay token drifted ({drift})"),
        });
    }
    if tape.is_rejected() {
        return Some(Proof::Unknown {
            reason: UnknownReason::DriftedReplay,
            detail: format!("{suite}: replay token was rejected by assume()"),
        });
    }
    match outcome {
        Ok(()) => None,
        Err(detail) => {
            let notes = tape
                .notes()
                .iter()
                .map(|n| (n.name.clone(), n.value.clone()))
                .collect();
            Some(Proof::Violated {
                id: FailureId::in_suite(suite, op, kind),
                detail,
                witness: Witness::Tape(TapeWitness {
                    attempt: 0,
                    seed: 0,
                    draws: decoded.draws,
                    token: tok.to_owned(),
                    shrink_steps: 0,
                    shrink_accepted: 0,
                    shrink_exhausted: false,
                    notes,
                }),
                secondary: Vec::new(),
            })
        }
    }
}

/// Pure property-based check returning a [`Proof`] (`Sampled`, `Violated` with shrunk `bt1_`
/// witness, or `Unknown` on `NoTrials`/`AllRejected`/`DriftedReplay`).
pub fn check(options: &TrialOptions, mut pred: impl FnMut(&mut Tape) -> bool) -> Proof<()> {
    let suite = resolve_suite(&options.name, "property");
    if !options.replay.is_empty() {
        return replay_one_token(
            suite,
            &options.replay,
            "property",
            FailureKind::Property,
            |t| {
                if pred(t) {
                    Ok(())
                } else {
                    Err(format!("{suite}: property returned false"))
                }
            },
        )
        .unwrap_or(Proof::Sampled {
            accepted: 1,
            rejected: 0,
        });
    }
    for tok in &options.regress {
        if let Some(v) = replay_one_token(suite, tok, "property", FailureKind::Property, |t| {
            if pred(t) {
                Ok(())
            } else {
                Err(format!("{suite}: regression witness still fails"))
            }
        }) {
            return v;
        }
    }
    if options.trials == 0 {
        return Proof::Unknown {
            reason: UnknownReason::NoTrials,
            detail: format!("{suite}: trials == 0"),
        };
    }

    let mut accepted = 0u64;
    let mut rejected = 0u64;
    for attempt in 0..options.trials {
        let mut tape = trial_tape(options.seed, attempt);
        let ok = pred(&mut tape);
        if tape.is_rejected() {
            rejected += 1;
            continue;
        }
        if !ok {
            let witness = shrink_tape_witness(
                suite,
                attempt,
                options.seed,
                &tape,
                options.shrink_replays,
                |t| !pred(t),
            );
            return Proof::Violated {
                id: FailureId::in_suite(suite, "property", FailureKind::Property),
                detail: format!("{suite}: property failed on attempt {attempt}"),
                witness: Witness::Tape(witness),
                secondary: Vec::new(),
            };
        }
        accepted += 1;
    }

    if accepted == 0 {
        Proof::Unknown {
            reason: UnknownReason::AllRejected,
            detail: format!("{suite}: all {rejected} trial(s) rejected by assume()"),
        }
    } else {
        Proof::Sampled { accepted, rejected }
    }
}

/// Fail-by-default shell over [`check`]: panics with shrunk `bt1_` token on violation/unknown.
pub fn property(options: &TrialOptions, pred: impl FnMut(&mut Tape) -> bool) {
    check(options, pred).assert_ok();
}

/// Pure differential check comparing `fast` against `oracle` on generated inputs `I`, shrinking
/// divergences via [`ShrinkCursor`].
pub fn check_compare<I, O>(
    options: &TrialOptions,
    mut gen: impl FnMut(&mut Tape) -> I,
    mut fast: impl FnMut(&I) -> O,
    mut oracle: impl FnMut(&I) -> O,
) -> Proof<()>
where
    O: PartialEq + fmt::Debug,
{
    let suite = resolve_suite(&options.name, "compare");
    let mut run_cmp = |t: &mut Tape| -> Result<(), String> {
        let input = gen(t);
        if t.is_rejected() {
            return Ok(());
        }
        let got = fast(&input);
        let exp = oracle(&input);
        if got == exp {
            Ok(())
        } else {
            Err(format!(
                "{suite}: fast ({got:?}) diverged from oracle ({exp:?})"
            ))
        }
    };

    if !options.replay.is_empty() {
        return replay_one_token(
            suite,
            &options.replay,
            "compare",
            FailureKind::DiffDiverge,
            run_cmp,
        )
        .unwrap_or(Proof::Sampled {
            accepted: 1,
            rejected: 0,
        });
    }
    for tok in &options.regress {
        if let Some(v) = replay_one_token(
            suite,
            tok,
            "compare",
            FailureKind::DiffDiverge,
            &mut run_cmp,
        ) {
            return v;
        }
    }
    if options.trials == 0 {
        return Proof::Unknown {
            reason: UnknownReason::NoTrials,
            detail: format!("{suite}: trials == 0"),
        };
    }

    let mut accepted = 0u64;
    let mut rejected = 0u64;
    for attempt in 0..options.trials {
        let mut tape = trial_tape(options.seed, attempt);
        let res = run_cmp(&mut tape);
        if tape.is_rejected() {
            rejected += 1;
            continue;
        }
        if let Err(detail) = res {
            let witness = shrink_tape_witness(
                suite,
                attempt,
                options.seed,
                &tape,
                options.shrink_replays,
                |t| run_cmp(t).is_err(),
            );
            return Proof::Violated {
                id: FailureId::in_suite(suite, "compare", FailureKind::DiffDiverge),
                detail,
                witness: Witness::Tape(witness),
                secondary: Vec::new(),
            };
        }
        accepted += 1;
    }

    if accepted == 0 {
        Proof::Unknown {
            reason: UnknownReason::AllRejected,
            detail: format!("{suite}: all {rejected} trial(s) rejected"),
        }
    } else {
        Proof::Sampled { accepted, rejected }
    }
}

/// Fail-by-default shell over [`check_compare`].
pub fn compare<I, O>(
    options: &TrialOptions,
    gen: impl FnMut(&mut Tape) -> I,
    fast: impl FnMut(&I) -> O,
    oracle: impl FnMut(&I) -> O,
) where
    O: PartialEq + fmt::Debug,
{
    check_compare(options, gen, fast, oracle).assert_ok();
}

/// Result of a reachability-tracked simulation campaign.
#[derive(Clone, Debug)]
pub struct SimOutcome {
    pub verdict: Proof<()>,
    pub reach: ReachTracker,
}

/// Run a multi-trial simulation campaign pairing [`Tape`] draws with a campaign-wide
/// [`ReachTracker`] (checking immediate `always`/`unreachable` failures mid-trial with ShortLex
/// shrinking, and end-of-campaign `sometimes`/`reachable`/vacuous-`always` contracts at the end).
pub fn simulate(
    options: &TrialOptions,
    template: &ReachTracker,
    mut run: impl FnMut(&mut Tape, &mut ReachTracker),
) -> SimOutcome {
    let suite = resolve_suite(&options.name, "simulate");
    let mut campaign_reach = template.clone();
    if options.trials == 0 {
        return SimOutcome {
            verdict: Proof::Unknown {
                reason: UnknownReason::NoTrials,
                detail: format!("{suite}: trials == 0"),
            },
            reach: campaign_reach,
        };
    }

    let mut accepted = 0u64;
    let mut rejected = 0u64;
    for attempt in 0..options.trials {
        let mut tape = trial_tape(options.seed, attempt);
        let mut trial_reach = template.clone();
        run(&mut tape, &mut trial_reach);
        if tape.is_rejected() {
            rejected += 1;
            continue;
        }
        if let Some(fail) = trial_reach.immediate_failure().cloned() {
            let target_id = fail.failure_id(suite);
            let witness = shrink_tape_witness(
                suite,
                attempt,
                options.seed,
                &tape,
                options.shrink_replays,
                |t| {
                    let mut rt = template.clone();
                    run(t, &mut rt);
                    rt.immediate_failure()
                        .is_some_and(|f| f.failure_id(suite) == target_id)
                },
            );
            campaign_reach.merge(&trial_reach);
            return SimOutcome {
                verdict: Proof::Violated {
                    id: target_id,
                    detail: fail.detail().to_owned(),
                    witness: Witness::Tape(witness),
                    secondary: Vec::new(),
                },
                reach: campaign_reach,
            };
        }
        campaign_reach.merge(&trial_reach);
        accepted += 1;
    }

    if accepted == 0 {
        return SimOutcome {
            verdict: Proof::Unknown {
                reason: UnknownReason::AllRejected,
                detail: format!("{suite}: all {rejected} trial(s) rejected"),
            },
            reach: campaign_reach,
        };
    }

    let end_fails = campaign_reach.check_all();
    if let Some((first, rest)) = end_fails.split_first() {
        let secondary = rest.iter().map(|f| f.failure_id(suite)).collect();
        return SimOutcome {
            verdict: Proof::Violated {
                id: first.failure_id(suite),
                detail: first.detail().to_owned(),
                witness: Witness::Tape(TapeWitness {
                    attempt: options.trials,
                    seed: options.seed,
                    draws: Vec::new(),
                    token: String::new(),
                    shrink_steps: 0,
                    shrink_accepted: 0,
                    shrink_exhausted: false,
                    notes: Vec::new(),
                }),
                secondary,
            },
            reach: campaign_reach,
        };
    }

    SimOutcome {
        verdict: Proof::Sampled { accepted, rejected },
        reach: campaign_reach,
    }
}

/// Strictly replay a saved `bt1_` token against a simulation closure.
pub fn replay_simulate(
    token: &str,
    template: &ReachTracker,
    mut run: impl FnMut(&mut Tape, &mut ReachTracker),
) -> SimOutcome {
    let mut rt = template.clone();
    let decoded = match decode_token(token) {
        Ok(rp) => rp,
        Err(err) => {
            return SimOutcome {
                verdict: Proof::Unknown {
                    reason: UnknownReason::DriftedReplay,
                    detail: format!("simulate: invalid replay token: {err}"),
                },
                reach: rt,
            };
        }
    };
    let suite = if decoded.suite.is_empty() {
        "simulate".to_owned()
    } else {
        decoded.suite
    };
    let mut tape = Tape::replaying_strict(decoded.draws.clone());
    tape.set_tracing(true);
    run(&mut tape, &mut rt);
    if let Some(drift) = tape.check_exact() {
        return SimOutcome {
            verdict: Proof::Unknown {
                reason: UnknownReason::DriftedReplay,
                detail: format!("{suite}: replay token drifted ({drift})"),
            },
            reach: rt,
        };
    }
    if let Some(fail) = rt.immediate_failure().cloned() {
        let notes = tape
            .notes()
            .iter()
            .map(|n| (n.name.clone(), n.value.clone()))
            .collect();
        return SimOutcome {
            verdict: Proof::Violated {
                id: fail.failure_id(&suite),
                detail: fail.detail().to_owned(),
                witness: Witness::Tape(TapeWitness {
                    attempt: 0,
                    seed: 0,
                    draws: decoded.draws,
                    token: token.to_owned(),
                    shrink_steps: 0,
                    shrink_accepted: 0,
                    shrink_exhausted: false,
                    notes,
                }),
                secondary: Vec::new(),
            },
            reach: rt,
        };
    }
    SimOutcome {
        verdict: Proof::Sampled {
            accepted: 1,
            rejected: 0,
        },
        reach: rt,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reach::ReachKind;

    #[test]
    fn property_shrinks_and_replays_bt1_token_exactly() {
        let opts = TrialOptions {
            name: "pagination".to_owned(),
            seed: 0,
            trials: 64,
            ..TrialOptions::default()
        };
        let proof = check(&opts, |t| {
            let rows = t.pick(1000);
            t.show("rows", rows);
            (rows / 25) * 25 >= rows
        });
        let Proof::Violated {
            witness: Witness::Tape(tw),
            ..
        } = proof
        else {
            panic!("expected Violated, got {proof:?}");
        };
        assert_eq!(tw.draws, vec![1]);
        assert_eq!(tw.notes, vec![("rows".to_owned(), "1".to_owned())]);

        // Replaying the emitted token reproduces the exact violation.
        let replay = check(
            &TrialOptions {
                name: "pagination".to_owned(),
                replay: tw.token.clone(),
                ..TrialOptions::default()
            },
            |t| {
                let rows = t.pick(1000);
                (rows / 25) * 25 >= rows
            },
        );
        assert!(replay.is_violated());

        // Token minted for "pagination" is refused when replayed under a different suite name.
        let wrong_suite = check(
            &TrialOptions {
                name: "other_suite".to_owned(),
                replay: tw.token.clone(),
                ..TrialOptions::default()
            },
            |t| {
                let rows = t.pick(1000);
                (rows / 25) * 25 >= rows
            },
        );
        assert!(matches!(
            wrong_suite,
            Proof::Unknown {
                reason: UnknownReason::DriftedReplay,
                ..
            }
        ));

        // Drifted token (extra draw not consumed) returns Unknown(DriftedReplay).
        let drifted = check(
            &TrialOptions {
                name: "pagination".to_owned(),
                replay: encode_token("pagination", &[1, 2]),
                ..TrialOptions::default()
            },
            |t| {
                let rows = t.pick(1000);
                (rows / 25) * 25 >= rows
            },
        );
        assert!(matches!(
            drifted,
            Proof::Unknown {
                reason: UnknownReason::DriftedReplay,
                ..
            }
        ));

        // AllRejected and NoTrials both return Unknown (never Sampled).
        assert!(matches!(
            check(
                &TrialOptions {
                    trials: 0,
                    ..TrialOptions::default()
                },
                |_| true
            ),
            Proof::Unknown {
                reason: UnknownReason::NoTrials,
                ..
            }
        ));
        assert!(matches!(
            check(
                &TrialOptions {
                    trials: 16,
                    ..TrialOptions::default()
                },
                |t| {
                    t.assume(false);
                    true
                }
            ),
            Proof::Unknown {
                reason: UnknownReason::AllRejected,
                ..
            }
        ));
        // Partial rejections are tracked accurately separately from accepted trials.
        let partial = check(
            &TrialOptions {
                seed: 3,
                trials: 20,
                ..TrialOptions::default()
            },
            |t| {
                let x = t.pick(4);
                t.assume(x != 0);
                true
            },
        );
        let Proof::Sampled { accepted, rejected } = partial else {
            panic!("expected Sampled");
        };
        assert_eq!(accepted + rejected, 20);
        assert!(rejected > 0 && accepted > 0);

        // Shrinker must NEVER accept a candidate rejected by `assume()` even when pred returns false!
        let rejected_shrink = check(
            &TrialOptions {
                name: "shrink_respects_assume".to_owned(),
                seed: 1,
                trials: 64,
                shrink_replays: 400,
                ..TrialOptions::default()
            },
            |t| {
                let x = t.int_span(0, 100);
                t.assume(x >= 10);
                if x < 10 {
                    return false;
                }
                x < 20
            },
        );
        let Proof::Violated {
            witness: Witness::Tape(tw),
            ..
        } = rejected_shrink
        else {
            panic!("expected Violated witness");
        };
        let mut rt = Tape::replaying(tw.draws);
        let x = rt.int_span(0, 100);
        rt.assume(x >= 10);
        assert!(
            !rt.is_rejected(),
            "shrunk witness must never be rejected by assume()"
        );
        assert_eq!(x, 20, "minimal non-rejected failing value must be 20");
    }

    #[test]
    fn compare_catches_divergence_and_simulate_tracks_reach_contracts() {
        let diff = check_compare(
            &TrialOptions {
                name: "max_cmp".to_owned(),
                trials: 50,
                ..TrialOptions::default()
            },
            |t| t.vec(8, |t| t.uint_span(0, 50)),
            |xs| xs.iter().copied().max().unwrap_or(0).min(40), // buggy cap at 40
            |xs| xs.iter().copied().max().unwrap_or(0),
        );
        assert!(diff.is_violated());

        let mut tmpl = ReachTracker::new();
        tmpl.expect(ReachKind::Always, "non_neg");
        tmpl.expect(ReachKind::Sometimes, "hit_high");
        let sim = simulate(
            &TrialOptions {
                name: "reach_sim".to_owned(),
                trials: 64,
                ..TrialOptions::default()
            },
            &tmpl,
            |t, rt| {
                let v = t.uint_span(0, 10);
                rt.always("non_neg", v <= 10);
                rt.sometimes("hit_high", v >= 8);
                rt.maximize("peak", v as i64);
            },
        );
        sim.verdict.assert_ok();
        assert!(sim.reach.watermark("peak").unwrap().best >= 8);
    }

    #[test]
    fn consecutive_trial_tapes_are_decorrelated() {
        let mut streams: Vec<Vec<u64>> = Vec::new();
        for attempt in 1..=16u64 {
            let mut t = trial_tape(42, attempt);
            let draws: Vec<u64> = (0..8).map(|_| t.pick_u64()).collect();
            streams.push(draws);
        }
        for pair in streams.windows(2) {
            // Regression guard: stepping raw state by SplitMix64's gamma made trial `k+1`'s
            // prefix `[0..7]` equal trial `k`'s shifted slice `[1..8]`.
            assert_ne!(
                &pair[1][..7],
                &pair[0][1..8],
                "consecutive trial tapes must not slide along the same shifted Rng stream"
            );
            assert_ne!(pair[0], pair[1]);
        }
    }
}

//! Optional [`glyph_sim::ChoiceSource`] bridge for [`crate::tape::Tape`].
//!
//! Enabled via `glyph-verify = { ..., features = ["sim"] }`, keeping default `glyph-verify`
//! strictly zero-dependency while allowing any `glyph-sim` filesystem/network/clock simulation
//! (`SimFs`, `SimNet`, `SimPoll`) to draw directly from a [`Tape`] and automatically
//! ShortLex-shrink fault schedules into compact `bt1_` replay tokens via [`crate::pbt::check`].
//!
//! ## Choice layout & replay notes
//! - `ChoiceSource::pick(bound)` clamps `bound == 0` to `1` (returning `0`), matching
//!   [`glyph_sim::ChoiceSource::pick`] on [`glyph_sim::SimTape`] 1:1.
//! - Choice `0` is always the healthy / no-fault path in both `glyph-sim` and `glyph-verify`.
//! - **Inherent vs trait `uint_span`:** [`Tape::uint_span`] (inherent) draws one unit pick when
//!   `lo >= hi` and one `pick_u64` for a full range, whereas [`glyph_sim::ChoiceSource::uint_span`]
//!   (trait default) draws none when `lo >= hi` and two 32-bit picks for a full range. Draw-vector
//!   parity with [`glyph_sim::SimTape`] therefore holds for code generic over
//!   [`glyph_sim::ChoiceSource`] (or calling `ChoiceSource::*` explicitly).
//! - **Strict-replay EOF padding:** in `StrictReplay` mode, reading past EOF records drift and
//!   appends a `0` pad draw; callers converting via [`tape_to_sim_replay`] should check
//!   [`Tape::check_exact`] first if they need to reject drifted runs.

use crate::tape::Tape;

impl glyph_sim::ChoiceSource for Tape {
    #[inline]
    fn pick(&mut self, bound: u64) -> u64 {
        Self::pick(self, bound.max(1))
    }
}

/// Convert the recorded draw prefix of a [`Tape`] into a strict-replay [`glyph_sim::SimTape`]
/// (or vice versa via [`sim_tape_to_verify_tape`]).
///
/// If `tape` ran in `StrictReplay` mode, check [`Tape::check_exact`] before calling this helper
/// so EOF zero-padding from a drifted replay is not mistaken for clean draws.
#[must_use]
pub fn tape_to_sim_replay(tape: &Tape) -> glyph_sim::SimTape {
    glyph_sim::SimTape::replaying_strict(tape.used_draws())
}

/// Convert a [`glyph_sim::SimTape`]'s recorded draw vector into a strict-replay [`Tape`].
#[must_use]
pub fn sim_tape_to_verify_tape(tape: &glyph_sim::SimTape) -> Tape {
    Tape::replaying_strict(tape.draws().to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Proof, Witness};
    use crate::pbt::{check, TrialOptions};
    use glyph_sim::{ChoiceSource, NetFaults, OpenHow, SimAddr, SimFs, SimFsFaults, SimNet};

    fn run_choice_script(
        src: &mut impl ChoiceSource,
    ) -> (u64, u64, u64, u64, u64, u64, bool, bool, bool, bool) {
        let p0 = src.pick(0);
        let p1 = src.pick(1);
        let p7 = src.pick(7);
        let eq = src.uint_span(5, 5);
        let mid = src.uint_span(10, 20);
        let full = src.uint_span(0, u64::MAX);
        let b = src.bool_choice();
        let r0 = src.roll_one_in(0);
        let r1 = src.roll_one_in(1);
        let r4 = src.roll_one_in(4);
        (p0, p1, p7, eq, mid, full, b, r0, r1, r4)
    }

    #[test]
    fn choice_source_bound_zero_clamps_cleanly_and_matches_sim_tape_draw_layout() {
        let mut t = Tape::fresh(42);
        let expected = run_choice_script(&mut t);
        assert_eq!(expected.0, 0);
        assert_eq!(expected.1, 0);
        assert!(expected.2 < 7);
        assert_eq!(expected.3, 5);
        assert!((10..=20).contains(&expected.4));
        assert!(!expected.7);
        assert!(expected.8);

        // Exact replay parity into glyph_sim::SimTape across ALL 10 draws (including u64::MAX).
        let mut st = tape_to_sim_replay(&t);
        assert_eq!(run_choice_script(&mut st), expected);
        assert_eq!(st.check_exact(), None);

        // Exact reverse parity back into Tape::replaying_strict across ALL 10 draws.
        let mut t2 = sim_tape_to_verify_tape(&st);
        assert_eq!(run_choice_script(&mut t2), expected);
        assert_eq!(t2.check_exact(), None);

        // Verify exact recorded values (including upper boundary `bound - 1`) are returned
        // faithfully without off-by-one clamping.
        let mut exact_t = Tape::replaying_strict(vec![0, 1, 6, 15]);
        assert_eq!(ChoiceSource::pick(&mut exact_t, 2), 0);
        assert_eq!(ChoiceSource::pick(&mut exact_t, 2), 1);
        assert_eq!(ChoiceSource::pick(&mut exact_t, 7), 6);
        assert_eq!(ChoiceSource::pick(&mut exact_t, 16), 15);
        assert_eq!(exact_t.check_exact(), None);

        // Negative strict-replay drift checks on BOTH directions (`tape_to_sim_replay` and
        // `sim_tape_to_verify_tape` must build strict tapes, not clamping tapes!).
        let mut st_drift = tape_to_sim_replay(&t);
        let _ = ChoiceSource::pick(&mut st_drift, 1); // stop early -> unread draws drift
        assert!(st_drift.check_exact().is_some());

        let mut st_oob = tape_to_sim_replay(&exact_t);
        let _ = ChoiceSource::pick(&mut st_oob, 2);
        let _ = ChoiceSource::pick(&mut st_oob, 1); // recorded 1 >= bound 1 -> strict OOB drift
        assert!(st_oob.check_exact().is_some());

        let mut t2_drift = sim_tape_to_verify_tape(&st);
        let _ = run_choice_script(&mut t2_drift);
        let _ = ChoiceSource::pick(&mut t2_drift, 2); // extra draw past EOF -> strict EOF drift
        assert!(t2_drift.check_exact().is_some());

        let mut exact_sim = glyph_sim::SimTape::replaying_strict(vec![6]);
        let _ = ChoiceSource::pick(&mut exact_sim, 7);
        let mut t2_oob = sim_tape_to_verify_tape(&exact_sim);
        let _ = ChoiceSource::pick(&mut t2_oob, 3); // recorded 6 >= bound 3 -> strict width drift
        assert!(t2_oob.check_exact().is_some());
    }

    #[test]
    fn verify_tape_shrinks_sim_fs_tear_and_sim_net_short_write_to_bt1_tokens() {
        // 1. Naive non-atomic multi-sector overwrite under SimFs power loss shrinks to a minimal
        //    bt1_ tear witness and replays deterministically.
        let payload_a = vec![b'A'; 1024];
        let payload_b = vec![b'B'; 1024];
        let mut fs_prop = |tape: &mut Tape| {
            let mut fs = SimFs::new(SimFsFaults::clean());
            fs.create_dir("/cfg").unwrap();
            let fd = fs
                .open("/cfg/state.json", OpenHow::write_create_trunc())
                .unwrap();
            fs.write_fd(fd, &payload_a).unwrap();
            fs.sync(fd).unwrap();
            fs.close(fd).unwrap();
            let dfd = fs.open("/cfg", OpenHow::dir()).unwrap();
            fs.sync(dfd).unwrap();
            fs.close(dfd).unwrap();

            // Naive in-place overwrite without temp+fsync+rename!
            let fd2 = fs.open("/cfg/state.json", OpenHow::read_write()).unwrap();
            fs.write_fd(fd2, &payload_b).unwrap();
            fs.close(fd2).unwrap();

            // Tape-driven power loss tears between A and B.
            fs.crash_from(tape);
            let after = fs.read("/cfg/state.json").unwrap();
            after == payload_a || after == payload_b
        };
        let verdict = check(
            &TrialOptions {
                name: "sim_fs_tear_shrink".to_owned(),
                seed: 7,
                trials: 64,
                shrink_replays: 256,
                ..TrialOptions::default()
            },
            &mut fs_prop,
        );
        let Proof::Violated {
            witness: Witness::Tape(tw),
            ..
        } = verdict
        else {
            panic!("expected SimFs tear violation");
        };
        assert!(tw.token.starts_with("bt1_"));
        // Strict token replay reproduces the exact same tear.
        let replay = check(
            &TrialOptions {
                name: "sim_fs_tear_shrink".to_owned(),
                replay: tw.token.clone(),
                ..TrialOptions::default()
            },
            &mut fs_prop,
        );
        assert!(replay.is_violated());

        // 2. Naive single-send assumption under SimNet short-write fault shrinks to minimal bt1_
        //    token and replays deterministically.
        let mut net_prop = |tape: &mut Tape| {
            let mut net = SimNet::new();
            net.set_faults(NetFaults {
                short_io: true,
                ..NetFaults::none()
            });
            let addr = SimAddr::local("srv");
            let lfd = net.listen(addr.clone(), 4).unwrap();
            let cfd = net.connect(addr, 0, tape).unwrap();
            let _sfd = net.accept(lfd, false, 0, tape).unwrap();
            let sent = net.send(cfd, &[1u8; 32], 0, tape).unwrap();
            sent == 32 // buggy assumption: assumes send never short-writes!
        };
        let net_verdict = check(
            &TrialOptions {
                name: "sim_net_short_write".to_owned(),
                seed: 11,
                trials: 64,
                shrink_replays: 256,
                ..TrialOptions::default()
            },
            &mut net_prop,
        );
        let Proof::Violated {
            witness: Witness::Tape(net_tw),
            ..
        } = net_verdict
        else {
            panic!("expected SimNet short-write violation");
        };
        assert!(net_tw.token.starts_with("bt1_"));
        let net_replay = check(
            &TrialOptions {
                name: "sim_net_short_write".to_owned(),
                replay: net_tw.token,
                ..TrialOptions::default()
            },
            &mut net_prop,
        );
        assert!(net_replay.is_violated());
    }
}

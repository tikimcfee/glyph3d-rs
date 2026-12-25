//! Unit and Relax integration tests for [`super::LiveRuntime`].

use glyph_port::MAX_LIVE_SOURCE_BYTES;

use super::*;

#[test]
fn hook_specs_table_covers_every_hook_kind_uniquely() {
    assert_eq!(HOOK_SPECS.len(), HookKind::ALL.len());
    let mut names = std::collections::BTreeSet::new();
    for kind in HookKind::ALL {
        let spec = hook_spec(kind);
        assert_eq!(spec.kind, kind);
        assert_eq!(spec.export_name, kind.export_name());
        assert!(names.insert(spec.export_name));
        assert!(spec.fuel_budget >= DEFAULT_FRAME_FUEL);
    }
    assert_eq!(hook_spec(HookKind::World).fuel_budget, DEFAULT_WORLD_FUEL);
}

#[test]
fn exclusive_owner_resolution_respects_priority_recency_and_suspension() {
    let a = ExclusiveCandidate {
        name: "alpha",
        enabled: true,
        faulted: false,
        has_hook: true,
        muted: false,
        priority: 0,
        activation_seq: 1,
    };
    let b = ExclusiveCandidate {
        name: "beta",
        enabled: true,
        faulted: false,
        has_hook: true,
        muted: false,
        priority: 0,
        activation_seq: 2,
    };
    let c = ExclusiveCandidate {
        name: "gamma",
        enabled: true,
        faulted: false,
        has_hook: true,
        muted: false,
        priority: 10,
        activation_seq: 0,
    };

    // Higher priority beats newer activation_seq.
    assert_eq!(resolve_exclusive_owner([a, b, c]), Some("gamma"));
    // Equal priority: most-recently-enabled/loaded wins.
    assert_eq!(resolve_exclusive_owner([a, b]), Some("beta"));

    // Disabling, muting, or faulting beta promotes alpha immediately.
    let mut b_disabled = b;
    b_disabled.enabled = false;
    assert_eq!(resolve_exclusive_owner([a, b_disabled]), Some("alpha"));

    let mut b_muted = b;
    b_muted.muted = true;
    assert_eq!(resolve_exclusive_owner([a, b_muted]), Some("alpha"));

    let mut b_faulted = b;
    b_faulted.faulted = true;
    assert_eq!(resolve_exclusive_owner([a, b_faulted]), Some("alpha"));

    // All disabled/muted -> None (triggers automatic teardown).
    let mut a_disabled = a;
    a_disabled.enabled = false;
    assert_eq!(resolve_exclusive_owner([a_disabled, b_disabled]), None);
}

#[test]
fn wrap_eval_snippet_wraps_bodies_preserves_full_eval_and_rejects_empty() {
    assert!(wrap_eval_snippet("   \n\t ").is_err());
    let big = "a".repeat(MAX_LIVE_SOURCE_BYTES + 1);
    assert!(wrap_eval_snippet(&big).is_err());

    let wrapped = wrap_eval_snippet("live::reply(h, \"ok\");").expect("wrap");
    assert!(wrapped.contains("pub fn eval(h: Host<LiveCtx>)"));
    assert!(wrapped.contains("live::reply(h, \"ok\");"));

    let explicit = "use glyph_live_api::{Host, LiveCtx};\npub fn eval(_h: Host<LiveCtx>) {}";
    assert_eq!(wrap_eval_snippet(explicit).expect("passthrough"), explicit);
}

#[cfg(not(relax))]
#[test]
fn non_relax_runtime_fails_fast_and_tracks_boot_errors() {
    assert!(!LiveRuntime::is_available());
    let mut rt = LiveRuntime::new();
    assert!(rt.is_empty());
    assert_eq!(rt.warm_up(), 0.0);
    assert!(!rt.has_active_hook(HookKind::World));
    assert_eq!(rt.owner_of(HookKind::World), None);
    assert_eq!(rt.owner_of(HookKind::Arrange), None);
    assert!(rt.program_summaries().is_empty());

    let v = rt.load_or_replace("badge", "pub fn hud() {}");
    assert!(!v.ok);
    assert_eq!(v.action, LoadAction::Refused);
    assert_eq!(v.error.as_deref(), Some(NOT_LIVE_ERROR));

    let sv = rt.stream("badge", "pub fn hud() {}", true);
    assert!(!sv.ok);
    assert_eq!(sv.status, StreamStatus::Refused);
    assert_eq!(sv.error.as_deref(), Some(NOT_LIVE_ERROR));

    assert_eq!(
        rt.set_enabled("badge", false),
        Err(NOT_LIVE_ERROR.to_owned())
    );
    assert_eq!(
        rt.set_hook_muted("badge", HookKind::Hud, true),
        Err(NOT_LIVE_ERROR.to_owned())
    );

    let snap = Arc::new(HostSnapshot::default());
    let (ev, effs) = rt.eval_snippet("live::reply(h, \"hi\");", Arc::clone(&snap));
    assert!(!ev.ok);
    assert!(effs.is_empty());
    assert_eq!(ev.error.as_deref(), Some(NOT_LIVE_ERROR));

    assert!(!rt.unload("badge"));
    assert!(rt.source_of("badge").is_none());
    assert!(rt.list().is_empty());

    rt.record_boot_error("broken", "E0308".to_owned());
    assert_eq!(
        rt.boot_errors(),
        vec![("broken".to_owned(), "E0308".to_owned())]
    );
    assert!(!rt.unload("broken"));
    assert!(rt.boot_errors().is_empty());

    assert!(rt.run_huds(Arc::clone(&snap)).cards.is_empty());
    assert!(rt.run_arrange(Arc::clone(&snap)).overrides.is_empty());
    assert!(rt.run_world(Arc::clone(&snap)).output.is_none());
    assert!(rt.run_ticks(Arc::clone(&snap)).0.is_empty());
    assert!(rt
        .dispatch_event("badge", 1, "host", "hit", "btn", Arc::clone(&snap))
        .is_err());
    assert!(rt.dispatch_command("badge", "ping", snap).is_err());
}

#[cfg(relax)]
#[test]
fn relax_runtime_unified_abi_lifecycle_suspension_owners_and_eval() {
    use glyph_live_api::{Text64, WindowPoseInfo, EVENT_HIT, EVENT_IPC};

    let _guard = lock_relax_test();

    let make_snap = |time_s: f32| -> Arc<HostSnapshot> {
        Arc::new(HostSnapshot {
            viewport: [1600.0, 1000.0],
            time_s,
            dt_s: 0.016,
            fps: 120.0,
            frame_ms: 4.0,
            perspective: true,
            focused_window: 1,
            windows: vec![WindowPoseInfo {
                window_id: 1,
                translation: [0.0; 3],
                size: [600.0, 400.0],
                depth: 8.0,
                focused: true,
                urgent: false,
                title: Text64::from_str_trunc("term-1"),
                app_id: Text64::from_str_trunc("terminal"),
            }],
            local_terminal_group: Text64::from_str_trunc("live-test"),
            ..HostSnapshot::default()
        })
    };

    assert!(LiveRuntime::is_available());
    let mut rt = LiveRuntime::new();
    assert!(rt.is_empty());
    let _ = rt.warm_up();
    assert!(rt.is_empty());

    // 1. Stateless HUD load + render under unified Host<LiveCtx>.
    let hud_v1 = r#"
use glyph_live_api::{self as live, Host, LiveCtx};
pub fn hud(h: Host<LiveCtx>) {
    live::canvas_card(h, 20.0, 40.0, 240.0, 64.0);
    live::canvas_rect(h, 0.0, 0.0, 240.0, 64.0, [0.1, 0.1, 0.2, 0.9], [0.3, 0.7, 1.0, 1.0], 1.5, 8.0);
    live::canvas_text(h, 12.0, 20.0, "V1 HUD", 14.0, [1.0, 1.0, 1.0, 1.0]);
}
"#;
    let v = rt.load_or_replace("demo_hud", hud_v1);
    assert!(v.ok, "hud_v1 failed: {:?}", v.error);
    assert!(!rt.is_empty());
    assert_eq!(v.action, LoadAction::Loaded);
    assert_eq!(v.hooks, vec!["hud"]);

    let pass = rt.run_huds(make_snap(1.0));
    assert_eq!(pass.cards.len(), 1);
    assert_eq!(pass.cards[0].draw_list.texts[0].text, "V1 HUD");
    assert!(!pass.wants_tick);

    // 2. Sandbox containment: type error, std::fs, fuel loop, alloc bomb, panic all refused.
    let bad_type = r#"
use glyph_live_api::{Host, LiveCtx};
pub fn hud(_h: Host<LiveCtx>) { let _x: u32 = "nope"; }
"#;
    let v_err = rt.load_or_replace("demo_hud", bad_type);
    assert!(!v_err.ok);
    assert!(v_err
        .error
        .as_deref()
        .unwrap_or("")
        .contains("demo_hud.rs:"));

    let bad_fs = r#"
use glyph_live_api::{Host, LiveCtx};
pub fn hud(_h: Host<LiveCtx>) { let _ = std::fs::read_to_string("/etc/hostname"); }
"#;
    let v_fs = rt.load_or_replace("demo_hud", bad_fs);
    assert!(!v_fs.ok);
    assert!(v_fs.error.as_deref().unwrap_or("").contains("sandbox"));

    let bad_loop = r#"
use glyph_live_api::{Host, LiveCtx};
pub fn hud(_h: Host<LiveCtx>) { loop { std::hint::black_box(1u32); } }
"#;
    let v_loop = rt.load_or_replace("demo_hud", bad_loop);
    assert!(!v_loop.ok);
    assert!(v_loop.error.as_deref().unwrap_or("").contains("fuel"));

    let bad_alloc = r#"
use glyph_live_api::{Host, LiveCtx};
pub fn hud(_h: Host<LiveCtx>) {
    let mut keep = Vec::new();
    loop { keep.push(vec![0u8; 1024 * 1024]); }
}
"#;
    let v_alloc = rt.load_or_replace("demo_hud", bad_alloc);
    assert!(!v_alloc.ok);
    assert!(v_alloc
        .error
        .as_deref()
        .unwrap_or("")
        .contains("allocation"));

    let bad_panic = r#"
use glyph_live_api::{Host, LiveCtx};
pub fn hud(_h: Host<LiveCtx>) { panic!("boom"); }
"#;
    let v_panic = rt.load_or_replace("demo_hud", bad_panic);
    assert!(!v_panic.ok);
    assert!(v_panic.error.as_deref().unwrap_or("").contains("boom"));

    // V1 HUD survived every refused replacement intact.
    let pass = rt.run_huds(make_snap(1.5));
    assert_eq!(pass.cards[0].draw_list.texts[0].text, "V1 HUD");

    // 3. Runtime fault preserves last-good HUD rollback.
    let delayed_loop = r#"
use glyph_live_api::{self as live, Host, LiveCtx};
pub fn hud(h: Host<LiveCtx>) {
    live::canvas_card(h, 20.0, 40.0, 240.0, 64.0);
    live::canvas_text(h, 12.0, 20.0, "BEFORE FAULT", 14.0, [1.0, 1.0, 1.0, 1.0]);
    if live::time_s(h) > 0.5 { loop { std::hint::black_box(1u32); } }
}
"#;
    let v_dl = rt.load_or_replace("demo_hud", delayed_loop);
    assert!(v_dl.ok, "delayed_loop failed: {:?}", v_dl.error);
    let pass = rt.run_huds(make_snap(1.0));
    assert_eq!(pass.cards.len(), 1);
    assert!(pass.cards[0].faulted);
    assert_eq!(pass.cards[0].draw_list.texts[0].text, "BEFORE FAULT");
    assert_eq!(rt.take_fault_events().len(), 1);
    assert!(rt.unload("demo_hud"));

    // 4. Pure non-visual service program (on_command only — no render hook required!).
    let pure_cmd = r#"
use glyph_live_api::{self as live, Host, LiveCtx, LiveEffect};
pub fn on_command(h: Host<LiveCtx>) {
    let p = live::command_payload(h);
    let grp = live::local_terminal_group(h);
    live::emit(h, &LiveEffect::Notice { label: format!("cmd:{}", p.as_str()), color: [0.2, 0.9, 0.6, 1.0] });
    live::reply(h, &format!("ok:{}:{}", grp.as_str(), p.as_str()));
}
"#;
    let v_cmd = rt.load_or_replace("pure_tool", pure_cmd);
    assert!(v_cmd.ok, "pure_tool failed: {:?}", v_cmd.error);
    assert_eq!(v_cmd.hooks, vec!["on_command"]);
    let (effs, reply) = rt
        .dispatch_command("pure_tool", "hello", make_snap(0.0))
        .expect("dispatch_command");
    assert_eq!(reply.as_deref(), Some("ok:live-test:hello"));
    assert!(matches!(
        &effs[0],
        LiveEffect::Notice { label, .. } if label == "cmd:hello"
    ));

    // 5. Stateful resident program + enable/disable preserving Inst + per-hook mute teardown!
    let stateful_v1 = r#"
use glyph_live_api::{self as live, Host, LiveCtx, EVENT_HIT, EVENT_IPC};
pub struct Counter { pub clicks: u32, pub last_ipc: String }
pub fn init() -> Box<Counter> { Box::new(Counter { clicks: 0, last_ipc: String::new() }) }
pub fn hud(st: &Counter, h: Host<LiveCtx>) {
    live::canvas_card(h, 10.0, 10.0, 200.0, 50.0);
    live::canvas_text(h, 8.0, 8.0, &format!("v1 clicks={} ipc={}", st.clicks, st.last_ipc), 14.0, [1.0; 4]);
}
pub fn arrange(st: &Counter, h: Host<LiveCtx>) {
    let n = live::pose_window_count(h);
    for i in 0..n {
        live::pose_set_window(h, i, (i as f32) * 500.0, 0.0, (st.clicks as f32) * 10.0, -0.2, 0.0, 1.0, 1.0);
    }
}
pub fn on_event(st: &mut Counter, h: Host<LiveCtx>) {
    let kind = live::event_kind(h);
    let pay = live::event_payload(h);
    if kind == EVENT_IPC {
        let top = live::event_topic(h);
        st.last_ipc = format!("{}:{}", top.as_str(), pay.as_str());
        live::reply(h, &st.last_ipc);
        return;
    }
    if (kind == EVENT_HIT || kind == live::EVENT_COMMAND) && pay.as_str() == "bump" {
        st.clicks += 1;
        live::reply(h, &format!("clicks={}", st.clicks));
        live::redraw(h);
    }
}
"#;
    let v_st = rt.load_or_replace("stateful", stateful_v1);
    assert!(v_st.ok, "stateful_v1 failed: {:?}", v_st.error);
    assert!(v_st.has_state);
    assert_eq!(rt.owner_of(HookKind::Arrange).as_deref(), Some("stateful"));

    let (effs, r1) = rt
        .dispatch_event("stateful", EVENT_HIT, "host", "hit", "bump", make_snap(0.0))
        .expect("hit bump");
    assert_eq!(r1.as_deref(), Some("clicks=1"));
    assert!(effs.contains(&LiveEffect::Redraw));

    // IPC delivery sets structured topic/payload cleanly.
    let (_, r_ipc) = rt
        .dispatch_event("stateful", EVENT_IPC, "peer", "sync", "42", make_snap(0.0))
        .expect("ipc");
    assert_eq!(r_ipc.as_deref(), Some("sync:42"));

    // Disable stateful -> automatic teardown (0 HUD cards, 0 arrange overrides, no active hook).
    let info_off = rt.set_enabled("stateful", false).expect("disable");
    assert!(!info_off.enabled);
    assert!(!info_off.arrange_owner);
    assert!(!rt.has_active_hook(HookKind::Arrange));
    assert!(!rt.has_renderable_hud());
    assert!(rt.run_huds(make_snap(0.0)).cards.is_empty());
    assert!(rt.run_arrange(make_snap(0.0)).overrides.is_empty());
    assert!(rt
        .dispatch_command("stateful", "bump", make_snap(0.0))
        .is_err());

    // Re-enable -> Inst state (`clicks == 1`, `last_ipc == "sync:42"`) survives with ZERO recompile!
    let info_on = rt.set_enabled("stateful", true).expect("enable");
    assert!(info_on.enabled);
    assert!(info_on.arrange_owner);
    let huds = rt.run_huds(make_snap(0.0));
    assert_eq!(
        huds.cards[0].draw_list.texts[0].text,
        "v1 clicks=1 ipc=sync:42"
    );
    let arr = rt.run_arrange(make_snap(0.0));
    assert_eq!(arr.overrides[0].unwrap().translation[2], 10.0);

    // Per-hook mute: mute `arrange` only -> HUD still renders, arrange poses withdrawn!
    let info_muted = rt
        .set_hook_muted("stateful", HookKind::Arrange, true)
        .expect("mute arrange");
    assert_eq!(info_muted.muted_hooks, vec!["arrange"]);
    assert!(!info_muted.arrange_owner);
    assert!(rt.run_arrange(make_snap(0.0)).overrides.is_empty());
    assert_eq!(rt.run_huds(make_snap(0.0)).cards.len(), 1);
    let _ = rt
        .set_hook_muted("stateful", HookKind::Arrange, false)
        .expect("unmute arrange");

    // 6. Exclusive owner competition: second arrange program with higher priority wins,
    //    and disabling it hands ownership immediately back to `stateful`.
    let high_prio_arr = r#"
use glyph_live_api::{self as live, Host, LiveCtx};
pub fn priority() -> i32 { 10 }
pub fn arrange(h: Host<LiveCtx>) {
    live::pose_set_window(h, 0, 999.0, 0.0, 77.0, 0.0, 0.0, 1.0, 1.0);
}
"#;
    let v_hp = rt.load_or_replace("prio_arr", high_prio_arr);
    assert!(v_hp.ok, "prio_arr failed: {:?}", v_hp.error);
    assert_eq!(rt.owner_of(HookKind::Arrange).as_deref(), Some("prio_arr"));
    let arr_hp = rt.run_arrange(make_snap(0.0));
    assert_eq!(arr_hp.owner.as_deref(), Some("prio_arr"));
    assert_eq!(arr_hp.overrides[0].unwrap().translation[0], 999.0);

    rt.set_enabled("prio_arr", false).expect("disable prio_arr");
    assert_eq!(rt.owner_of(HookKind::Arrange).as_deref(), Some("stateful"));
    let arr_back = rt.run_arrange(make_snap(0.0));
    assert_eq!(arr_back.owner.as_deref(), Some("stateful"));
    assert_eq!(arr_back.overrides[0].unwrap().translation[2], 10.0);

    // 7. In-place patch preserves Inst (`clicks == 1`)!
    let stateful_v2 = stateful_v1.replace("v1 clicks=", "v2 clicks=");
    let v_st2 = rt.load_or_replace("stateful", &stateful_v2);
    assert!(v_st2.ok, "stateful_v2 failed: {:?}", v_st2.error);
    assert_eq!(v_st2.action, LoadAction::Patched);
    let huds = rt.run_huds(make_snap(0.0));
    assert_eq!(
        huds.cards[0].draw_list.texts[0].text,
        "v2 clicks=1 ipc=sync:42"
    );

    // 8. One-shot `eval_snippet`: good + adversarial (discarding partial effects on fault).
    let before_count = rt.loaded_count();
    let (ev_ok, ev_effs) = rt.eval_snippet(
        r#"
        let n = live::window_count(h);
        live::toggle_dock(h);
        live::reply(h, &format!("eval-wins={n}"));
        "#,
        make_snap(0.0),
    );
    assert!(ev_ok.ok, "eval failed: {:?}", ev_ok.error);
    assert_eq!(ev_ok.reply.as_deref(), Some("eval-wins=1"));
    assert!(ev_effs.contains(&LiveEffect::ToggleDock));
    assert_eq!(
        rt.loaded_count(),
        before_count,
        "eval must unload cleanly without polluting process table"
    );

    let (ev_fs, ev_fs_effs) = rt.eval_snippet(
        r#"let _ = std::fs::read_to_string("/etc/passwd");"#,
        make_snap(0.0),
    );
    assert!(!ev_fs.ok);
    assert!(ev_fs_effs.is_empty());

    let (ev_panic, ev_panic_effs) = rt.eval_snippet(
        r#"live::toggle_dock(h); panic!("abort eval");"#,
        make_snap(0.0),
    );
    assert!(!ev_panic.ok);
    assert!(
        ev_panic_effs.is_empty(),
        "faulted eval must discard partial effects"
    );

    let (ev_loop, ev_loop_effs) = rt.eval_snippet(
        r#"live::toggle_dock(h); loop { std::hint::black_box(1u32); }"#,
        make_snap(0.0),
    );
    assert!(!ev_loop.ok);
    assert!(ev_loop.error.as_deref().unwrap_or("").contains("fuel"));
    assert!(ev_loop_effs.is_empty());

    // 8b. SFI-safe `HookKind::name_text()` callable from sandboxed Relax guests without
    //     touching host `.rodata` pointers outside the 4 GiB arena.
    let (ev_hk, _) = rt.eval_snippet(
        r#"
        use glyph_live_api::HookKind;
        let s = format!(
            "{},{},{},{},{},{}",
            HookKind::Event.name_text().as_str(),
            HookKind::Tick.name_text().as_str(),
            HookKind::Command.name_text().as_str(),
            HookKind::Arrange.name_text().as_str(),
            HookKind::World.name_text().as_str(),
            HookKind::Hud.name_text().as_str(),
        );
        live::reply(h, &s);
        "#,
        make_snap(0.0),
    );
    assert!(
        ev_hk.ok,
        "HookKind::name_text in Relax guest failed: {:?}",
        ev_hk.error
    );
    assert_eq!(
        ev_hk.reply.as_deref(),
        Some("on_event,on_tick,on_command,arrange,world,hud")
    );

    // 9. Streaming: prefix -> finish -> mid-stream rollback on bad finish.
    let full_stream = r#"
use glyph_live_api::{self as live, Host, LiveCtx};
fn banner() -> &'static str { "STREAMED V1" }
pub fn hud(h: Host<LiveCtx>) {
    live::canvas_card(h, 20.0, 120.0, 220.0, 48.0);
    live::canvas_text(h, 10.0, 12.0, banner(), 14.0, [1.0; 4]);
}
"#;
    let cut = full_stream.find("STREAMED").unwrap();
    let s1 = rt.stream("stream_mod", &full_stream[..cut], false);
    assert!(s1.ok, "stream prefix 1 failed: {:?}", s1.error);
    let s2 = rt.stream("stream_mod", full_stream, true);
    assert!(s2.ok, "stream finish failed: {:?}", s2.error);
    assert_eq!(s2.status, StreamStatus::Finished);

    let stream_v2 = full_stream.replace("STREAMED V1", "STREAMED V2");
    let cut_mid = stream_v2.find("live::canvas_text").unwrap();
    let s_mid = rt.stream("stream_mod", &stream_v2[..cut_mid], false);
    assert!(s_mid.ok, "stream mid failed: {:?}", s_mid.error);
    let bad_finish = stream_v2.replace(
        "live::canvas_text",
        "panic!(\"finish boom\"); live::canvas_text",
    );
    let s_bad = rt.stream("stream_mod", &bad_finish, true);
    assert!(!s_bad.ok);
    assert_eq!(rt.source_of("stream_mod"), Some(full_stream));

    assert_eq!(
        rt.dispatch_command("stateful", "bump", make_snap(0.0))
            .unwrap()
            .1
            .as_deref(),
        Some("clicks=2")
    );
    assert!(rt.unload("pure_tool"));
    assert!(rt.unload("stateful"));
    assert!(rt.unload("prio_arr"));
    assert!(rt.unload("stream_mod"));
    assert!(rt.is_empty());
}

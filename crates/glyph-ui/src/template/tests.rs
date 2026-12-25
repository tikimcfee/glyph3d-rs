//! Unit tests for declarative [`UiTemplate`], [`ProbeExpr`], string interpolation, and
//! [`ProbeRule`] evaluation.

use serde_json::json;

use super::*;
use crate::draw::{approx_text_width, UiDrawList};
use crate::layout::Size;
use crate::plugin_wire::validate_draw_list;
use crate::theme::ThemeTokens;

/// A realistic slice of Stage's `Inspect` snapshot.
fn inspect() -> serde_json::Value {
    json!({
        "uptime_secs": 12.5,
        "total_frames": 1500,
        "fps": 24.0,
        "render_ms_p50": 6.25,
        "render_ms_p95": 41.7,
        "window_count": 3,
        "providers": { "terminal": 2, "wayland": 1 },
        "adapters": ["fleet"],
        "phases": {
            "compose": { "p50_ms": 1.5, "p95_ms": 3.25 },
            "present": { "p50_ms": 0.25, "p95_ms": 0.5 }
        },
        "gpu_passes_ms": { "world": 2.5, "hud": 0.75 },
        "shader_errors": { "wall_cells.wgsl": "line 4: expected ';'" },
        "items": [ { "name": "alpha" }, { "name": "béta" } ],
        "dmabuf_enabled": true,
        "config_error": null,
        "title": "stage"
    })
}

fn ev(src: &str) -> ProbeValue {
    ProbeExpr::parse(src)
        .unwrap_or_else(|e| panic!("parse '{src}': {e}"))
        .eval(&inspect())
        .unwrap_or_else(|e| panic!("eval '{src}': {e}"))
}

fn num(src: &str) -> f64 {
    match ev(src) {
        ProbeValue::Number(n) => n,
        other => panic!("'{src}' gave {other:?}, expected a number"),
    }
}

fn s(src: &str) -> String {
    match ev(src) {
        ProbeValue::Str(v) => v,
        other => panic!("'{src}' gave {other:?}, expected a string"),
    }
}

fn b(src: &str) -> bool {
    match ev(src) {
        ProbeValue::Bool(v) => v,
        other => panic!("'{src}' gave {other:?}, expected a bool"),
    }
}

fn parse_err(src: &str) -> String {
    match ProbeExpr::parse(src) {
        Ok(e) => panic!("'{src}' parsed unexpectedly: {e:?}"),
        Err(e) => e,
    }
}

/// Full binary tree of `+` over `1` with `levels` levels: `2^levels - 1` AST nodes.
fn balanced(levels: u32) -> String {
    if levels <= 1 {
        "1".to_owned()
    } else {
        let sub = balanced(levels - 1);
        format!("({sub}+{sub})")
    }
}

#[test]
fn literals_and_arithmetic_precedence() {
    assert_eq!(num("1 + 2 * 3"), 7.0);
    assert_eq!(num("(1 + 2) * 3"), 9.0);
    assert_eq!(num("10 - 4 - 3"), 3.0, "subtraction is left-associative");
    assert_eq!(num("8 / 2 / 2"), 2.0, "division is left-associative");
    assert_eq!(num("-2 * 3"), -6.0);
    assert_eq!(num("- -4"), 4.0);
    assert_eq!(num("1.5e3"), 1500.0);
    assert_eq!(num("2E-1"), 0.2);
    assert!(!b("!true"));
    assert!(b("!!1"));
    assert!(b("!0") && b("!null") && b("!''"));
    assert_eq!(ev("null"), ProbeValue::Null);
    assert_eq!(s(r#""a\"b\\c""#), "a\"b\\c");
    assert_eq!(s(r"'it\'s'"), "it's");
    assert_eq!(s(r#""x\ny\tz""#), "x\ny\tz");
    assert_eq!(s("'fps ' + 60"), "fps 60");
    assert_eq!(s("'v' + missing"), "v-");
    assert_eq!(s("1 + '2'"), "12");
    assert_eq!(ev("true + 1"), ProbeValue::Null);
    assert_eq!(ev("-'x'"), ProbeValue::Null);
}

#[test]
fn division_by_zero_and_overflow_yield_null() {
    assert_eq!(ev("1 / 0"), ProbeValue::Null);
    assert_eq!(ev("0 / 0"), ProbeValue::Null);
    assert_eq!(ev("-(1 / 0)"), ProbeValue::Null);
    assert_eq!(ev("1e308 * 10"), ProbeValue::Null);
    assert_eq!(ev("fps / (window_count - 3)"), ProbeValue::Null);
    assert_eq!(num("fps / 2"), 12.0);
}

#[test]
fn comparisons_and_equality() {
    assert!(b("fps < 30") && b("fps <= 24") && !b("fps > 24") && b("fps >= 24"));
    assert!(b("'abc' < 'abd'") && b("'b' > 'a'") && !b("'a' < 'a'"));
    assert!(b("title == 'stage'") && b("title != 'wall'"));
    assert!(b("null == null") && b("missing == null") && b("config_error == null"));
    assert!(b("dmabuf_enabled == true"));
    assert!(!b("1 == '1'"), "mixed types are never equal");
    assert!(b("1 != '1'"));
    assert!(!b("1 < '2'") && !b("true < 2"), "mixed ordering is false");
    assert!(!b("null < 1") && !b("null >= 1"));
    assert!(b("1 + 1 == 2"), "arithmetic binds tighter than equality");
    assert!(b("1 < 2 == true"), "comparison binds tighter than equality");
}

#[test]
fn logic_short_circuits_and_coalesce() {
    assert!(b("true && 1") && !b("true && 0") && b("0 || 'x'") && !b("0 || ''"));
    assert!(b("fps < 30 && window_count > 2"));
    assert!(b("true || false && false"), "&& binds tighter than ||");

    // 255-node right-hand side: `false || rhs` needs 257 steps, `true || rhs` only 2.
    let heavy = balanced(8);
    assert_eq!(num(&heavy), 128.0, "255 steps fit the 256-step budget");
    assert!(b(&format!("true || {heavy}")), "|| skips its right side");
    assert!(!b(&format!("false && {heavy}")), "&& skips its right side");
    assert_eq!(
        num(&format!("1 ?? {heavy}")),
        1.0,
        "?? skips its right side"
    );
    for src in [
        format!("false || {heavy}"),
        format!("true && {heavy}"),
        format!("null ?? {heavy}"),
    ] {
        let e = ProbeExpr::parse(&src)
            .unwrap()
            .eval(&inspect())
            .unwrap_err();
        assert!(e.contains("steps"), "{src}: {e}");
    }

    assert_eq!(num("missing ?? 5"), 5.0);
    assert_eq!(num("fps ?? 5"), 24.0);
    assert_eq!(num("0 ?? 5"), 0.0, "?? only replaces null");
    assert_eq!(ev("false ?? 1"), ProbeValue::Bool(false));
    assert_eq!(num("a ?? b ?? 7"), 7.0);
    assert!(b("missing ?? 0 < 30"), "?? binds tighter than comparison");
    assert_eq!(num("missing ?? 1 + 1"), 2.0, "?? binds looser than +");
    assert_eq!(
        ev("providers ?? 3"),
        ProbeValue::Null,
        "an object is present for ?? but reads as null"
    );
}

#[test]
fn json_paths_dotted_and_indexed() {
    assert_eq!(num("fps"), 24.0);
    assert_eq!(num("phases.compose.p95_ms"), 3.25);
    assert_eq!(num("providers.wayland"), 1.0);
    assert_eq!(s("items[0].name"), "alpha");
    assert_eq!(s("items[1]['name']"), "béta");
    assert_eq!(num("gpu_passes_ms[\"world\"]"), 2.5);
    assert_eq!(
        s("items['0'].name"),
        "alpha",
        "a numeric key indexes an array"
    );
    assert_eq!(
        s("shader_errors['wall_cells.wgsl']"),
        "line 4: expected ';'"
    );
    for missing in [
        "nope",
        "nope.deeper.still",
        "items[9]",
        "items[0].nope",
        "fps.x",
        "fps[0]",
        "title[0]",
        "providers[0]",
        "config_error.x",
    ] {
        assert_eq!(ev(missing), ProbeValue::Null, "{missing}");
    }
    assert_eq!(ev("providers"), ProbeValue::Null, "objects read as null");
    assert_eq!(ev("adapters"), ProbeValue::Null, "arrays read as null");
    let e = ProbeExpr::parse("shader_errors").unwrap();
    assert!(
        e.eval_bool(&inspect()).unwrap(),
        "non-empty object is truthy"
    );
    assert!(!e.eval_bool(&json!({ "shader_errors": {} })).unwrap());
}

#[test]
fn builtins() {
    assert_eq!(num("round(2.5)"), 3.0);
    assert_eq!(num("round(-2.5)"), -3.0);
    assert_eq!(num("round(2.71828, 2)"), 2.72);
    assert_eq!(num("round(1.23456789, 99)"), 1.234568, "digits clamp to 6");
    assert_eq!(num("round(1234.5, -3)"), 1235.0, "digits clamp to 0");
    assert_eq!(ev("round('x')"), ProbeValue::Null);
    assert_eq!(s("fmt(2.71828, 2)"), "2.72");
    assert_eq!(s("fmt(fps, 0)"), "24");
    assert_eq!(s("fmt(1, 9)"), "1.000000");
    assert_eq!(s("fmt(missing, 2)"), "-");
    assert_eq!(s("fmt('x', 2)"), "-");
    assert_eq!(num("min(3, fps)"), 3.0);
    assert_eq!(num("max(3, fps)"), 24.0);
    assert_eq!(ev("min(3, 'a')"), ProbeValue::Null);
    assert_eq!(num("clamp(fps, 0, 10)"), 10.0);
    assert_eq!(num("clamp(-5, 0, 10)"), 0.0);
    assert_eq!(num("clamp(5, 10, 0)"), 0.0, "lo > hi never panics");
    assert_eq!(num("abs(-2.5)"), 2.5);
    assert_eq!(num("len('héllo')"), 5.0, "len counts chars, not bytes");
    assert_eq!(num("len(adapters)"), 1.0);
    assert_eq!(num("len(providers)"), 2.0);
    assert_eq!(num("len(shader_errors)"), 1.0);
    assert_eq!(num("len(items)"), 2.0);
    assert_eq!(num("len(missing)"), 0.0);
    assert_eq!(ev("len(5)"), ProbeValue::Null);
    assert!(b("exists(fps)") && b("exists(providers)") && b("exists(adapters)"));
    assert!(!b("exists(missing)") && !b("exists(config_error)"));
    assert!(b("len(shader_errors) > 0"));

    for bad in [
        "round()",
        "round(1, 2, 3)",
        "fmt(1)",
        "clamp(1, 2)",
        "len()",
    ] {
        assert!(parse_err(bad).contains("argument"), "{bad}");
    }
    assert!(parse_err("nope(1)").contains("unknown function"));
}

#[test]
fn parse_errors_are_clean() {
    for bad in [
        "",
        "   ",
        "1 +",
        "(1",
        "1)",
        "1 2",
        "a.",
        "a.1",
        "a[-1]",
        "a[x]",
        "a[1.5]",
        "a['k'",
        "\"open",
        "'bad \\q'",
        "1e999",
        "a = b",
        "a & b",
        "a | b",
        "a ? b",
        "fps @ 2",
        "round(1,)",
    ] {
        parse_err(bad);
    }
}

#[test]
fn expression_length_depth_and_step_bounds() {
    let at_cap = format!("1{}", " ".repeat(MAX_EXPR_LEN - 1));
    assert_eq!(
        ProbeExpr::parse(&at_cap).unwrap().source().len(),
        MAX_EXPR_LEN
    );
    let over = format!("1{}", " ".repeat(MAX_EXPR_LEN));
    assert!(parse_err(&over).contains("length"));

    let wrap =
        |open: &str, close: &str, n: usize| format!("{}1{}", open.repeat(n), close.repeat(n));
    // Nesting at exactly the cap parses; one more fails, for every nesting form.
    assert_eq!(
        num(&wrap("(", ")", MAX_EXPR_DEPTH)),
        1.0,
        "24 parens fit the cap"
    );
    assert!(parse_err(&wrap("(", ")", MAX_EXPR_DEPTH + 1)).contains("depth"));
    assert!(ProbeExpr::parse(&wrap("-", "", MAX_EXPR_DEPTH - 1)).is_ok());
    assert!(parse_err(&wrap("!", "", MAX_EXPR_DEPTH + 1)).contains("depth"));
    assert!(ProbeExpr::parse(&wrap("abs(", ")", MAX_EXPR_DEPTH - 1)).is_ok());
    assert!(parse_err(&wrap("abs(", ")", MAX_EXPR_DEPTH + 1)).contains("depth"));
    // A flat left-deep chain is as deep as it is long.
    let chain = |ops: usize| format!("1{}", "+1".repeat(ops));
    assert_eq!(num(&chain(MAX_EXPR_DEPTH - 1)), MAX_EXPR_DEPTH as f64);
    assert!(parse_err(&chain(MAX_EXPR_DEPTH)).contains("depth"));
    // Deep hostile input never overflows the stack.
    assert!(parse_err(&"(".repeat(1000)).contains("depth"));

    // A shallow (depth 9) but wide tree: 511 nodes > 256 steps.
    let wide = balanced(9);
    assert!(wide.len() <= MAX_EXPR_LEN);
    let e = ProbeExpr::parse(&wide)
        .unwrap()
        .eval(&inspect())
        .unwrap_err();
    assert!(e.contains("steps"), "{e}");
    let e = ProbeExpr::parse(&wide)
        .unwrap()
        .eval_bool(&inspect())
        .unwrap_err();
    assert!(e.contains("steps"), "{e}");
}

#[test]
fn interpolation_and_escapes() {
    let d = inspect();
    let it = |t: &str| interpolate_template_str(t, &d).unwrap_or_else(|e| panic!("{t}: {e}"));
    assert_eq!(it("FPS {{fps}}"), "FPS 24");
    assert_eq!(it("{{fmt(render_ms_p95, 1)}} ms p95"), "41.7 ms p95");
    assert_eq!(it("{{ round(fps / 7, 2) }}"), "3.43");
    assert_eq!(it("plain text"), "plain text");
    assert_eq!(it(""), "");
    assert_eq!(it("{{missing}}"), "-");
    assert_eq!(it("{{dmabuf_enabled}}"), "true");
    assert_eq!(it("{{items[1].name}}!"), "béta!");
    assert_eq!(it(r"\{\{literal\}\} {{fps}}"), "{{literal}} 24");
    assert_eq!(it(r"a\\b \n"), r"a\b \n");
    assert_eq!(it("{ lone } braces"), "{ lone } braces");
    assert_eq!(
        it("{{ '}}' + 'x' }}"),
        "}}x",
        "}} inside a string does not close"
    );
    assert_eq!(it("{{fps}}}"), "24}");

    for bad in [
        "{{fps",
        "x }} y",
        "{{}}",
        "{{   }}",
        "{{ 1 + }}",
        "{{ nope(1) }}",
        "{{ '}} }}",
    ] {
        assert!(validate_template_str(bad).is_err(), "{bad}");
        assert!(interpolate_template_str(bad, &d).is_err(), "{bad}");
    }

    let at_cap = "{{1}}".repeat(MAX_INTERP_SEGMENTS);
    assert_eq!(it(&at_cap), "1".repeat(MAX_INTERP_SEGMENTS));
    let over = "{{1}}".repeat(MAX_INTERP_SEGMENTS + 1);
    assert!(validate_template_str(&over)
        .unwrap_err()
        .contains("segments"));

    let heavy = format!("{{{{{}}}}}", balanced(9));
    assert!(
        validate_template_str(&heavy).is_ok(),
        "steps are an eval bound"
    );
    assert!(interpolate_template_str(&heavy, &d)
        .unwrap_err()
        .contains("steps"));
}

#[test]
fn color_refs_and_specs() {
    let theme = ThemeTokens::dark();
    let d = inspect();
    assert_eq!(
        ColorRef::Spec("$theme.accent".into())
            .resolve(&theme)
            .unwrap(),
        theme.accent.0
    );
    assert!(ColorRef::Spec("#38bdf8".into()).validate().is_ok());
    let e = ColorRef::Spec("$theme.nope".into()).validate().unwrap_err();
    assert!(e.contains("nope"), "{e}");
    for bad in ["#zzzzzz", "#fff", "38bdf8", ""] {
        assert!(ColorRef::Spec(bad.into()).validate().is_err(), "{bad}");
    }
    assert!(ColorRef::Rgba([0.0, 0.5, 1.0, 1.0]).validate().is_ok());
    assert!(ColorRef::Rgba([0.0, 1.5, 1.0, 1.0]).validate().is_err());
    assert!(ColorRef::Rgba([f32::NAN, 0.0, 0.0, 1.0])
        .validate()
        .is_err());

    let spec: ColorSpec = serde_json::from_value(json!({
        "if": "fps < 30", "then": "$theme.urgent", "else": "$theme.ok"
    }))
    .unwrap();
    assert!(spec.validate().is_ok());
    assert_eq!(spec.resolve(&theme, &d).unwrap(), theme.border_urgent.0);
    assert_eq!(
        spec.resolve(&theme, &json!({ "fps": 60 })).unwrap(),
        [0.28, 0.84, 0.48, 1.0]
    );
    let bad_cond: ColorSpec = serde_json::from_value(json!({
        "if": "fps <", "then": "#ffffff", "else": "#000000"
    }))
    .unwrap();
    assert!(bad_cond.validate().is_err());
    let bad_branch: ColorSpec = serde_json::from_value(json!({
        "if": "true", "then": "#ffffff", "else": "$theme.nope"
    }))
    .unwrap();
    assert!(bad_branch.validate().is_err());
}

/// Realistic perf card exercising every node kind, a conditional color, guards, and a hit id.
fn perf_card() -> UiTemplate {
    serde_json::from_value(json!({
        "id": "perf.card-1",
        "title": "Stage {{fmt(fps, 0)}} fps",
        "anchor": "top_right",
        "offset": [10.0, 20.0],
        "root": {
            "kind": "box",
            "flow": "Column",
            "gap": 4.0,
            "padding": { "top": 4.0, "right": 4.0, "bottom": 4.0, "left": 4.0 },
            "bg": { "if": "fps < 30", "then": "$theme.urgent", "else": "$theme.surface" },
            "border": "#38bdf8",
            "border_width": 1.0,
            "radius": 6.0,
            "hit_id": "perf.toggle",
            "children": [
                { "kind": "text", "text": "p95 {{fmt(render_ms_p95, 1)}} ms",
                  "color": "$theme.text_muted" },
                { "kind": "spacer", "height": { "Fixed": 6.0 } },
                { "kind": "bar", "value": "phases.compose.p95_ms", "max": "10",
                  "width": 100.0, "height": 6.0, "label": "compose" },
                { "kind": "text", "text": "SHADER ERRORS",
                  "visible_if": "len(shader_errors) > 0" },
                { "kind": "text", "text": "never", "visible_if": "fps > 1000" }
            ]
        }
    }))
    .expect("perf card JSON")
}

fn texts(dl: &UiDrawList) -> Vec<&str> {
    dl.texts.iter().map(|t| t.text.as_str()).collect()
}

#[test]
fn template_renders_every_node_kind() {
    let theme = ThemeTokens::dark();
    let t = perf_card();
    t.validate().expect("valid template");
    let (rect, dl) = t
        .render(&inspect(), (800.0, 600.0), &theme)
        .unwrap()
        .expect("visible");
    validate_draw_list(&dl).unwrap();
    assert_eq!((rect[2], rect[3]), dl.size);
    assert!(rect[2] > 0.0 && rect[3] > 0.0);
    assert_eq!(
        texts(&dl),
        vec!["Stage 24 fps", "p95 41.7 ms", "compose", "SHADER ERRORS"],
        "title, text, bar label, guarded text; the fps>1000 child is hidden"
    );

    // Title card frame + divider, then the root box with the conditional (urgent) bg.
    assert_eq!(dl.rects[0].rect, [0.0, 0.0, rect[2], rect[3]]);
    assert_eq!(dl.rects[0].fill, theme.bg_panel.0);
    let root_box = dl
        .rects
        .iter()
        .find(|r| r.fill == theme.border_urgent.0)
        .expect("fps < 30 selects the urgent bg");
    assert_eq!(root_box.border_width, 1.0);
    assert!(root_box.border[2] > 0.9, "border #38bdf8");
    let muted = dl.texts.iter().find(|t| t.text.starts_with("p95")).unwrap();
    assert_eq!(muted.color, theme.text_muted.0);

    // Bar track 100 wide, fill 3.25 / 10 of it, both left-aligned on the same row.
    let track = dl
        .rects
        .iter()
        .find(|r| r.fill == theme.bg_raised.0 && (r.rect[2] - 100.0).abs() < 1e-3)
        .expect("bar track");
    let fill = dl
        .rects
        .iter()
        .find(|r| r.fill == theme.accent.0)
        .expect("bar fill");
    assert!((fill.rect[2] - 32.5).abs() < 1e-3, "{:?}", fill.rect);
    assert_eq!((fill.rect[0], fill.rect[1]), (track.rect[0], track.rect[1]));
    assert!(fill.z > track.z);
    let label = dl.texts.iter().find(|t| t.text == "compose").unwrap();
    assert!(
        label.pos[0] >= track.rect[0] + 100.0,
        "label right of the track"
    );

    // Hit box covers the root box and hit-tests from its center.
    assert_eq!(dl.hit_boxes.len(), 1);
    assert_eq!(dl.hit_boxes[0].rect, root_box.rect);
    let [hx, hy, hw, hh] = dl.hit_boxes[0].rect;
    assert_eq!(
        dl.hit_test(hx + hw * 0.5, hy + hh * 0.5),
        Some("perf.toggle")
    );

    // Column children stack without vertical overlap, in order, inside the card.
    let ys: Vec<(f32, f32)> = dl.texts.iter().map(|t| (t.pos[1], t.font_px)).collect();
    for pair in ys.windows(2) {
        assert!(pair[1].0 >= pair[0].0 + pair[0].1, "overlap: {ys:?}");
    }
    for t in &dl.texts {
        assert!(t.pos[0] >= 0.0 && t.pos[1] >= 0.0 && t.pos[1] < rect[3]);
        assert!(t.max_width.unwrap() <= rect[2] - t.pos[0] + 1e-3);
    }

    // Healthy data flips the bg and hides the guarded child.
    let mut healthy = inspect();
    healthy["fps"] = json!(60.0);
    healthy["shader_errors"] = json!({});
    let (_, dl) = t.render(&healthy, (800.0, 600.0), &theme).unwrap().unwrap();
    assert!(dl
        .rects
        .iter()
        .any(|r| r.fill == theme.bg_panel.0 && r.z > 0.5));
    assert!(!dl.rects.iter().any(|r| r.fill == theme.border_urgent.0));
    assert!(!texts(&dl).contains(&"SHADER ERRORS"));
    assert!(texts(&dl).contains(&"Stage 60 fps"));
}

#[test]
fn right_aligned_text_hugs_the_row_end() {
    let t: UiTemplate = serde_json::from_value(json!({
        "id": "row",
        "width": { "Fixed": 300.0 },
        "root": {
            "kind": "box", "flow": "Row", "width": { "Fill": { "weight": 1.0 } },
            "children": [
                { "kind": "text", "text": "fps" },
                { "kind": "text", "text": "{{fps}}", "align_right": true }
            ]
        }
    }))
    .unwrap();
    t.validate().unwrap();
    let theme = ThemeTokens::dark();
    let (rect, dl) = t
        .render(&inspect(), (800.0, 600.0), &theme)
        .unwrap()
        .unwrap();
    assert_eq!(rect[2], 300.0);
    let v = dl.texts.iter().find(|t| t.text == "24").unwrap();
    let w = approx_text_width("24", theme.font_px);
    assert!((v.pos[0] + w - 300.0).abs() < 1e-3, "{:?}", v.pos);
    assert_eq!(dl.texts[0].pos[0], 0.0);
}

#[test]
fn anchors_place_and_clamp_the_card() {
    let theme = ThemeTokens::dark();
    let mut t: UiTemplate = serde_json::from_value(json!({
        "id": "a",
        "offset": [10.0, 20.0],
        "root": { "kind": "spacer", "width": { "Fixed": 100.0 }, "height": { "Fixed": 50.0 } }
    }))
    .unwrap();
    let out = (800.0, 600.0);
    for (anchor, expect) in [
        (TemplateAnchor::TopLeft, [10.0, 20.0]),
        (TemplateAnchor::TopRight, [690.0, 20.0]),
        (TemplateAnchor::BottomLeft, [10.0, 530.0]),
        (TemplateAnchor::BottomRight, [690.0, 530.0]),
        (TemplateAnchor::Center, [360.0, 295.0]),
    ] {
        t.anchor = anchor;
        let (rect, dl) = t.render(&json!({}), out, &theme).unwrap().unwrap();
        assert_eq!(rect, [expect[0], expect[1], 100.0, 50.0], "{anchor:?}");
        assert!(dl.rects.is_empty() && dl.texts.is_empty());
    }

    // Offsets pushing the card off screen are clamped inside the output.
    for (anchor, offset) in [
        (TemplateAnchor::TopLeft, [5000.0, -5000.0]),
        (TemplateAnchor::BottomRight, [-5000.0, 5000.0]),
        (TemplateAnchor::Center, [9e9, 9e9]),
    ] {
        t.anchor = anchor;
        t.offset = offset;
        let (r, _) = t.render(&json!({}), out, &theme).unwrap().unwrap();
        assert!(r[0] >= 0.0 && r[0] + r[2] <= out.0, "{anchor:?} {r:?}");
        assert!(r[1] >= 0.0 && r[1] + r[3] <= out.1, "{anchor:?} {r:?}");
    }

    // A card larger than the output is clamped to it.
    t.offset = [0.0, 0.0];
    t.anchor = TemplateAnchor::TopLeft;
    let (r, dl) = t.render(&json!({}), (60.0, 30.0), &theme).unwrap().unwrap();
    assert_eq!(r, [0.0, 0.0, 60.0, 30.0]);
    assert_eq!(dl.size, (60.0, 30.0));
}

#[test]
fn visibility_and_degenerate_outputs() {
    let theme = ThemeTokens::dark();
    let mut t = perf_card();
    assert!(t.is_visible(&inspect()));
    t.visible_if = Some("fps < 10".into());
    assert!(!t.is_visible(&inspect()));
    assert_eq!(t.render(&inspect(), (800.0, 600.0), &theme).unwrap(), None);
    t.visible_if = Some("fps <".into());
    assert!(!t.is_visible(&inspect()), "a broken guard hides the card");
    t.visible_if = None;
    for out in [
        (0.0, 600.0),
        (800.0, -1.0),
        (f32::NAN, 600.0),
        (800.0, f32::INFINITY),
    ] {
        assert_eq!(t.render(&inspect(), out, &theme).unwrap(), None, "{out:?}");
    }
    // A root hidden by its guard with no title leaves nothing to draw.
    let hidden: UiTemplate = serde_json::from_value(json!({
        "id": "h", "root": { "kind": "text", "text": "x", "visible_if": "false" }
    }))
    .unwrap();
    assert_eq!(
        hidden.render(&json!({}), (800.0, 600.0), &theme).unwrap(),
        None
    );
}

#[test]
fn template_validation_rejects_bad_input() {
    let ok = perf_card();
    ok.validate().unwrap();
    let bad = |f: &dyn Fn(&mut UiTemplate), why: &str| {
        let mut t = perf_card();
        f(&mut t);
        assert!(t.validate().is_err(), "accepted: {why}");
    };
    bad(&|t| t.id = String::new(), "empty id");
    bad(&|t| t.id = "has space".into(), "id with a space");
    bad(&|t| t.id = "x".repeat(MAX_TEMPLATE_ID_LEN + 1), "long id");
    bad(&|t| t.offset = [f32::NAN, 0.0], "NaN offset");
    bad(&|t| t.max_width = Some(-1.0), "negative max_width");
    bad(
        &|t| t.max_height = Some(f32::INFINITY),
        "infinite max_height",
    );
    bad(&|t| t.width = Size::Fixed(f32::NAN), "NaN width");
    bad(&|t| t.visible_if = Some("fps <".into()), "bad visible_if");
    bad(&|t| t.title = Some("{{fps".into()), "unclosed title");
    let with_root = |root: serde_json::Value| -> UiTemplate {
        serde_json::from_value(json!({ "id": "x", "root": root })).unwrap()
    };
    for (root, why) in [
        (json!({ "kind": "box", "gap": -1.0 }), "negative gap"),
        (json!({ "kind": "box", "radius": -2.0 }), "negative radius"),
        (
            json!({ "kind": "box", "border_width": -1.0 }),
            "negative border",
        ),
        (
            json!({ "kind": "box", "padding": { "top": -1.0, "right": 0.0, "bottom": 0.0, "left": 0.0 } }),
            "negative padding",
        ),
        (
            json!({ "kind": "box", "bg": "$theme.nope" }),
            "unknown theme token",
        ),
        (json!({ "kind": "box", "border": "#12345" }), "invalid hex"),
        (json!({ "kind": "box", "hit_id": "bad id" }), "bad hit_id"),
        (json!({ "kind": "box", "visible_if": "(" }), "bad box guard"),
        (
            json!({ "kind": "text", "text": "{{ }}" }),
            "empty interpolation",
        ),
        (json!({ "kind": "text", "text": "a }} b" }), "stray }}"),
        (
            json!({ "kind": "text", "text": "x", "font_px": 0.0 }),
            "zero font_px",
        ),
        (
            json!({ "kind": "text", "text": "x", "max_width": -1.0 }),
            "negative max_width",
        ),
        (
            json!({ "kind": "text", "text": "x", "color": { "if": "1 +", "then": "#ffffff", "else": "#000000" } }),
            "bad color condition",
        ),
        (
            json!({ "kind": "bar", "value": "fps +", "max": "1" }),
            "bad bar value",
        ),
        (
            json!({ "kind": "bar", "value": "1", "max": "" }),
            "empty bar max",
        ),
        (
            json!({ "kind": "bar", "value": "1", "max": "1", "label": "{{" }),
            "bad bar label",
        ),
        (
            json!({ "kind": "bar", "value": "1", "max": "1", "height": -3.0 }),
            "negative bar height",
        ),
        (
            json!({ "kind": "spacer", "width": { "Rel": -0.5 } }),
            "negative spacer",
        ),
    ] {
        assert!(with_root(root).validate().is_err(), "accepted: {why}");
    }
    assert!(
        serde_json::from_value::<UiTemplate>(json!({
            "id": "x", "root": { "kind": "spacer" }, "surprise": 1
        }))
        .is_err(),
        "unknown top-level fields are rejected"
    );
}

fn spacer() -> TemplateNode {
    TemplateNode::Spacer {
        width: Size::Fixed(1.0),
        height: Size::Fixed(1.0),
    }
}

fn column(children: Vec<TemplateNode>) -> TemplateNode {
    serde_json::from_value::<TemplateNode>(json!({ "kind": "box", "flow": "Column" }))
        .map(|mut n| {
            if let TemplateNode::Box { children: c, .. } = &mut n {
                *c = children;
            }
            n
        })
        .unwrap()
}

fn template(root: TemplateNode) -> UiTemplate {
    UiTemplate {
        id: "bounds".into(),
        title: None,
        anchor: TemplateAnchor::TopLeft,
        offset: [0.0, 0.0],
        width: Size::Fit,
        height: Size::Fit,
        max_width: None,
        max_height: None,
        visible_if: None,
        root,
    }
}

#[test]
fn node_count_and_depth_bounds() {
    let theme = ThemeTokens::dark();
    let out = (16_000.0, 16_000.0);
    // Root box + 255 spacers = 256 nodes fits; one more spacer does not.
    let at_cap = template(column(vec![spacer(); MAX_TEMPLATE_NODES - 1]));
    at_cap.validate().unwrap();
    assert!(at_cap.render(&json!({}), out, &theme).unwrap().is_some());
    let over = template(column(vec![spacer(); MAX_TEMPLATE_NODES]));
    assert!(over.validate().unwrap_err().contains("count"));
    assert!(
        over.render(&json!({}), out, &theme).is_err(),
        "render enforces the cap on unvalidated templates too"
    );

    let nested = |levels: usize| {
        let mut n = spacer();
        for _ in 1..levels {
            n = column(vec![n]);
        }
        template(n)
    };
    let deep_ok = nested(MAX_TEMPLATE_DEPTH);
    deep_ok.validate().unwrap();
    assert!(deep_ok.render(&json!({}), out, &theme).unwrap().is_some());
    let too_deep = nested(MAX_TEMPLATE_DEPTH + 1);
    assert!(too_deep.validate().unwrap_err().contains("depth"));
    assert!(too_deep.render(&json!({}), out, &theme).is_err());
}

#[test]
fn render_surfaces_eval_errors_and_never_emits_nan() {
    let theme = ThemeTokens::dark();
    let heavy: UiTemplate = serde_json::from_value(json!({
        "id": "heavy",
        "root": { "kind": "text", "text": format!("{{{{{}}}}}", balanced(9)) }
    }))
    .unwrap();
    heavy.validate().unwrap();
    assert!(heavy
        .render(&inspect(), (800.0, 600.0), &theme)
        .unwrap_err()
        .contains("steps"));

    // Hostile numbers: zero / negative / non-numeric bar inputs give an empty fill.
    for (value, max) in [("1", "0"), ("-5", "10"), ("'x'", "10"), ("1e308*10", "1")] {
        let t: UiTemplate = serde_json::from_value(json!({
            "id": "bar",
            "root": { "kind": "bar", "value": value, "max": max }
        }))
        .unwrap();
        t.validate().unwrap();
        let (_, dl) = t
            .render(&inspect(), (800.0, 600.0), &theme)
            .unwrap()
            .unwrap();
        assert_eq!(dl.rects.len(), 1, "track only for {value}/{max}");
    }
    let full: UiTemplate = serde_json::from_value(json!({
        "id": "bar", "root": { "kind": "bar", "value": "50", "max": "10" }
    }))
    .unwrap();
    let (_, dl) = full
        .render(&inspect(), (800.0, 600.0), &theme)
        .unwrap()
        .unwrap();
    assert_eq!(
        dl.rects[1].rect[2], dl.rects[0].rect[2],
        "ratio clamps to 1"
    );

    // Unvalidated hostile geometry still yields a valid (clamped) draw list.
    let wild: UiTemplate = serde_json::from_value(json!({
        "id": "wild",
        "root": { "kind": "box", "gap": -5.0, "radius": 1e30, "border_width": -1.0,
                  "bg": "#ffffff", "width": { "Fixed": 1e30 }, "height": { "Fixed": 40.0 },
                  "children": [ { "kind": "text", "text": "x", "max_width": -4.0 } ] }
    }))
    .unwrap();
    let (r, dl) = wild
        .render(&json!({}), (800.0, 600.0), &theme)
        .unwrap()
        .unwrap();
    assert_eq!(r[2], 800.0);
    validate_draw_list(&dl).unwrap();
}

#[test]
fn probe_rules_compile_and_evaluate_against_inspect() {
    let theme = ThemeTokens::dark();
    let d = inspect();
    let low_fps: ProbeRule = serde_json::from_value(json!({
        "id": "low-fps",
        "expr": "fps < 30 && total_frames > 100",
        "label": "FPS {{fmt(fps, 0)}} (p95 {{fmt(render_ms_p95, 1)}} ms)"
    }))
    .unwrap();
    let p = low_fps.compile().unwrap();
    assert_eq!(p.rule().severity, ProbeSeverity::Warn);
    let e = p.evaluate(&d, &theme);
    assert_eq!(
        e,
        ProbeEval {
            active: true,
            label: "FPS 24 (p95 41.7 ms)".into(),
            color: ProbeSeverity::Warn.default_color(&theme),
            error: None,
        }
    );
    let mut healthy = d.clone();
    healthy["fps"] = json!(120);
    assert!(!p.evaluate(&healthy, &theme).active);

    let shader = ProbeRule {
        id: "shader.errors".into(),
        expr: "len(shader_errors) > 0".into(),
        label: "{{len(shader_errors)}} shader error(s)".into(),
        severity: ProbeSeverity::Error,
        color: Some(ColorRef::Spec("#ff0000".into())),
    }
    .compile()
    .unwrap();
    let e = shader.evaluate(&d, &theme);
    assert!(e.active);
    assert_eq!(e.label, "1 shader error(s)");
    assert_eq!(e.color, [1.0, 0.0, 0.0, 1.0]);

    let wayland = ProbeRule {
        id: "no-wayland".into(),
        expr: "(providers.wayland ?? 0) == 0".into(),
        label: "no wayland clients".into(),
        severity: ProbeSeverity::Info,
        color: None,
    }
    .compile()
    .unwrap();
    assert!(!wayland.evaluate(&d, &theme).active);
    let e = wayland.evaluate(&json!({}), &theme);
    assert!(e.active);
    assert_eq!(e.color, theme.accent.0);

    let rule = |id: &str, expr: &str, label: &str, color: Option<&str>| ProbeRule {
        id: id.into(),
        expr: expr.into(),
        label: label.into(),
        severity: ProbeSeverity::Warn,
        color: color.map(|c| ColorRef::Spec(c.into())),
    };
    assert!(rule("bad id", "true", "x", None).compile().is_err());
    assert!(rule("ok", "fps <", "x", None).compile().is_err());
    assert!(rule("ok", "true", "{{fps", None).compile().is_err());
    assert!(rule("ok", "true", "x", Some("$theme.nope"))
        .compile()
        .is_err());

    // A step-cap overrun is reported, not panicked, and the probe reads inactive.
    let runaway = rule("runaway", &balanced(9), "x", None).compile().unwrap();
    let e = runaway.evaluate(&d, &theme);
    assert!(!e.active);
    assert!(e.error.unwrap().contains("steps"));
    // A label overrun keeps the predicate result and reports the error.
    let bad_label = rule("lbl", "true", &format!("{{{{{}}}}}", balanced(9)), None)
        .compile()
        .unwrap();
    let e = bad_label.evaluate(&d, &theme);
    assert!(e.active && e.error.is_some());
}

#[test]
fn identifiers() {
    for ok in [
        "a",
        "perf.card-1",
        "A_b.C-9",
        &"x".repeat(MAX_TEMPLATE_ID_LEN),
    ] {
        validate_identifier(ok).unwrap();
    }
    for bad in [
        "",
        "a b",
        "a/b",
        "é",
        "a\n",
        &"x".repeat(MAX_TEMPLATE_ID_LEN + 1),
    ] {
        assert!(validate_identifier(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn string_allocation_bombs_are_rejected() {
    // Depth-6 balanced `+` amplification over a 256-byte JSON string -> 16 KiB > 4 KiB cap.
    fn concat_tree(depth: usize) -> String {
        if depth == 0 {
            "s".to_owned()
        } else {
            format!("({}+{})", concat_tree(depth - 1), concat_tree(depth - 1))
        }
    }
    let expr = ProbeExpr::parse(&concat_tree(6)).unwrap();
    let data = json!({ "s": "a".repeat(256) });
    assert!(expr.eval(&data).unwrap_err().contains("cap"));

    // Oversize literal template string and oversize interpolated output rejected.
    let huge = "x".repeat(MAX_TEMPLATE_STR_BYTES + 1);
    assert!(validate_template_str(&huge).is_err());
    let big_interp = "{{s}}{{s}}";
    let big_data = json!({ "s": "a".repeat(MAX_INTERP_OUTPUT_BYTES / 2 + 1) });
    assert!(interpolate_template_str(big_interp, &big_data).is_err());

    // Oversize JSON string field rejected.
    let huge_field = json!({ "s": "a".repeat(MAX_EXPR_STRING_BYTES + 1) });
    assert!(ProbeExpr::parse("s").unwrap().eval(&huge_field).is_err());
}

#[test]
fn hit_id_allows_colon_and_unknown_node_fields_are_rejected() {
    validate_hit_id("close_template:card-1").unwrap();
    assert!(validate_hit_id("bad id").is_err());
    assert!(validate_hit_id(&"a".repeat(MAX_HIT_ID_LEN + 1)).is_err());

    let bad_node: Result<TemplateNode, _> = serde_json::from_value(json!({
        "kind": "text",
        "text": "hi",
        "visibleIf": "false"
    }));
    assert!(bad_node.is_err(), "unknown field must be rejected");
}

#[test]
fn unvalidated_nan_offset_title_bar_clipping_and_overlay_z() {
    let theme = ThemeTokens::dark();
    let data = inspect();
    let tpl: UiTemplate = serde_json::from_value(json!({
        "id": "card",
        "title": "A very long title that should clip cleanly inside the card bounds",
        "max_width": 160.0,
        "root": {
            "kind": "box",
            "flow": "Overlay",
            "children": [
                {
                    "kind": "box",
                    "children": [
                        { "kind": "bar", "value": "50", "max": "100", "width": 100.0, "label": "very long bar label" }
                    ]
                },
                {
                    "kind": "box",
                    "bg": "$theme.accent",
                    "hit_id": "close_template:card"
                }
            ]
        }
    }))
    .unwrap();
    tpl.validate().unwrap();
    let mut unvalidated = tpl.clone();
    unvalidated.offset = [f32::NAN, f32::INFINITY];
    let (rect, dl) = unvalidated
        .render(&data, (800.0, 600.0), &theme)
        .unwrap()
        .unwrap();
    assert!(rect.iter().all(|v| v.is_finite()), "rect={rect:?}");
    // Title text is clipped strictly inside the card's left+right padding.
    let title_run = dl
        .texts
        .iter()
        .find(|t| t.text.starts_with("A very long title"))
        .unwrap();
    let title_mw = title_run.max_width.expect("title max_width");
    assert!(
        title_mw <= rect[2] - 2.0 * theme.spacing + 1e-3,
        "title max_width {title_mw} exceeds inner card width {}",
        rect[2] - 2.0 * theme.spacing
    );
    // Later overlay sibling renders with strictly higher z than earlier deeper child.
    let accent_rect = dl.rects.iter().find(|r| r.fill == theme.accent.0).unwrap();
    let bar_rect = dl
        .rects
        .iter()
        .find(|r| r.fill == theme.bg_raised.0)
        .unwrap();
    assert!(
        accent_rect.z > bar_rect.z,
        "overlay sibling z ({}) must exceed earlier deeper child z ({})",
        accent_rect.z,
        bar_rect.z
    );
}

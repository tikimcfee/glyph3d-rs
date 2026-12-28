//! Unit tests for the native GPU-vector Agent Chat surface builder.

use super::*;
use crate::audit::{audit_draw_list, AuditConfig};
use crate::draw::UiDrawList;
use crate::plugin_wire::validate_draw_list;
use crate::theme::ThemeTokens;

fn center_of(rect: [f32; 4]) -> (f32, f32) {
    (rect[0] + rect[2] * 0.5, rect[1] + rect[3] * 0.5)
}

fn assert_strict_clean(label: &str, dl: &UiDrawList, theme: &ThemeTokens) {
    validate_draw_list(dl).unwrap_or_else(|e| panic!("{label}: validate_draw_list failed: {e}"));
    let strict = AuditConfig::strict().for_theme(theme);
    let mut warnings = Vec::new();
    audit_draw_list(dl, &strict, &mut warnings);
    assert!(
        warnings.is_empty(),
        "{label}: strict audit reported warnings: {warnings:?}"
    );
    // Keep ALL z values strictly below 3.5 (< 4.0 so WindowContent::Ui stays below z::TITLE).
    for r in &dl.rects {
        assert!(
            r.z >= 0.0 && r.z < 3.5,
            "{label}: rect z={} outside [0.0, 3.5)",
            r.z
        );
    }
    for t in &dl.texts {
        assert!(
            t.z >= 0.0 && t.z < 3.5,
            "{label}: text z={} outside [0.0, 3.5)",
            t.z
        );
    }
    for clip in &dl.clips {
        for r in &clip.rects {
            assert!(
                r.z >= 0.0 && r.z < 3.5,
                "{label}: clipped rect z={} outside [0.0, 3.5)",
                r.z
            );
        }
        for t in &clip.texts {
            assert!(
                t.z >= 0.0 && t.z < 3.5,
                "{label}: clipped text z={} outside [0.0, 3.5)",
                t.z
            );
        }
    }
}

fn sample_filters() -> Vec<ChatFilterChip> {
    vec![
        ChatFilterChip {
            id: "all".into(),
            label: "All".into(),
            count: 0,
            active: true,
        },
        ChatFilterChip {
            id: "talk".into(),
            label: "Talk".into(),
            count: 0,
            active: false,
        },
        ChatFilterChip {
            id: "edit".into(),
            label: "Edits".into(),
            count: 4,
            active: false,
        },
        ChatFilterChip {
            id: "command".into(),
            label: "Commands".into(),
            count: 7,
            active: false,
        },
        ChatFilterChip {
            id: "read".into(),
            label: "Reads".into(),
            count: 12,
            active: false,
        },
    ]
}

fn sample_blocks() -> Vec<ChatBlock> {
    vec![
        ChatBlock {
            id: 1,
            timestamp: "13:01".into(),
            abandoned: false,
            kind: ChatBlockKind::Notice {
                text: "Session resumed on wt/z3ui".into(),
            },
        },
        ChatBlock {
            id: 2,
            timestamp: "13:02".into(),
            abandoned: false,
            kind: ChatBlockKind::User {
                text: "Implement 3D ClipBox in crates/glyph-compose/src/renderer/window.rs".into(),
                origin: Some("fleet".into()),
            },
        },
        ChatBlock {
            id: 3,
            timestamp: "13:02".into(),
            abandoned: false,
            kind: ChatBlockKind::Thinking {
                text: "Line one of reasoning.\nLine two checking ClipBox math.\nLine three verifying z budget.".into(),
                expanded: false,
            },
        },
        ChatBlock {
            id: 4,
            timestamp: "13:03".into(),
            abandoned: false,
            kind: ChatBlockKind::ToolGroup {
                category: ChatToolCategory::Edit,
                calls: vec![
                    ChatToolItem {
                        call_id: "c1".into(),
                        name: "edit_file".into(),
                        category: ChatToolCategory::Edit,
                        target: "window.rs".into(),
                        detail: "+85 / -3".into(),
                        status: ChatToolStatus::Ok,
                        output: Some("Applied 4 edits cleanly.\nZero warnings.".into()),
                        expanded: true,
                    },
                    ChatToolItem {
                        call_id: "c2".into(),
                        name: "cargo_test".into(),
                        category: ChatToolCategory::Command,
                        target: "cargo nextest run -p glyph-compose".into(),
                        detail: "running".into(),
                        status: ChatToolStatus::Running,
                        output: None,
                        expanded: false,
                    },
                ],
                expanded: true,
            },
        },
        ChatBlock {
            id: 5,
            timestamp: "13:04".into(),
            abandoned: false,
            kind: ChatBlockKind::Assistant {
                text: "## Summary\n\nImplemented **3D oriented clipping** with `ClipBox::from_slab`.\n\n- Added `plan_ui_clips` in [window.rs](file:///tmp/window.rs)\n- See https://example.com/docs for details\n\n```rust\nlet clip = ClipBox::from_slab(sub_transform, sub_bounds);\nassert!(clip.contains_world(pt));\n```\n\n> Clips cleanly at any 3D tilt angle.".into(),
            },
        },
    ]
}

fn sample_model<'a>(filters: &'a [ChatFilterChip], blocks: &'a [ChatBlock]) -> AgentChatModel<'a> {
    AgentChatModel {
        agent_name: "stage-lane3",
        host: "workstation-1",
        harness: "agy",
        status_label: "RUN",
        status_color: [0.28, 0.82, 0.56, 1.0],
        waiting_hint: Some("Waiting on prompt — press Mod+Z to answer in terminal"),
        connection_label: "LIVE",
        blocks,
        filters,
        search_open: false,
        search_query: "",
        search_cursor: 0,
        search_matches: 0,
        composer_text: "looks good",
        composer_cursor: 5,
        composer_focused: true,
        composer_placeholder: "Message agent…",
        composer_error: None,
        has_older_history: true,
        loading_older: false,
        scroll_offset_px: 0.0,
        hovered_hit: None,
        font_px: 13.5,
    }
}

#[test]
fn chat_view_emits_clip_region_hit_boxes_markdown_code_and_passes_strict_audit() {
    let theme = ThemeTokens::dark();
    let filters = sample_filters();
    let blocks = sample_blocks();
    let model = sample_model(&filters, &blocks);

    let out = build_agent_chat_view(&model, 720.0, 900.0, &theme);
    assert_strict_clean("full-720x900", &out.draw_list, &theme);

    assert_eq!(out.viewport_height, out.list_rect[3]);
    assert!(out.content_height > 200.0);
    assert_eq!(out.search_rect, None);
    assert!(out.composer_rect[3] >= 40.0);
    assert_eq!(out.draw_list.clips.len(), 1);
    assert_eq!(out.draw_list.clips[0].rect, out.list_rect);

    // Every required interactive hit box is present and hit-testable at its center.
    let expected_hits = [
        CHAT_SEARCH_HIT_ID,
        "chat:filter:all",
        "chat:filter:edit",
        "chat:filter:command",
        CHAT_JUMP_TERMINAL_HIT_ID,
        CHAT_LOAD_OLDER_HIT_ID,
        "chat:toggle_block:3",
        "chat:toggle_block:4",
        "chat:toggle_call:4:0",
        "chat:toggle_call:4:1",
        CHAT_COMPOSER_HIT_ID,
        CHAT_SEND_HIT_ID,
    ];
    for id in expected_hits {
        let hb = out
            .draw_list
            .hit_boxes
            .iter()
            .find(|h| h.id == id)
            .unwrap_or_else(|| panic!("missing hit box '{id}'"));
        let (cx, cy) = center_of(hb.rect);
        assert_eq!(out.draw_list.hit_test(cx, cy), Some(id));
    }

    // Markdown code block text + clickable links are rendered inside the UiClipRegion.
    let clip = &out.draw_list.clips[0];
    assert!(clip
        .texts
        .iter()
        .any(|t| t.text.contains("ClipBox::from_slab")));
    assert!(clip.texts.iter().any(|t| t.text == "rust"));
    assert!(out.draw_list.hit_boxes.iter().any(
        |h| h.id.starts_with(CHAT_LINK_HIT_PREFIX) && h.id.contains("https://example.com/docs")
    ));
    assert!(out
        .draw_list
        .hit_boxes
        .iter()
        .any(|h| h.id.starts_with(CHAT_LINK_HIT_PREFIX) && h.id.contains("window.rs")));
}

#[test]
fn chat_view_search_open_waiting_error_and_scrollbar_scroll_cleanly() {
    let theme = ThemeTokens::dark();
    let filters = sample_filters();
    let mut blocks = sample_blocks();
    // Expand thinking block + add extra blocks so timeline overflows viewport cleanly.
    if let ChatBlockKind::Thinking { expanded, .. } = &mut blocks[2].kind {
        *expanded = true;
    }
    for i in 10..22 {
        blocks.push(ChatBlock {
            id: i,
            timestamp: "13:10".into(),
            abandoned: false,
            kind: ChatBlockKind::Assistant {
                text: format!(
                    "Turn {i}: verified `cargo nextest` and https://docs.rs/example/{i} passes."
                ),
            },
        });
    }

    let mut model = sample_model(&filters, &blocks);
    model.search_open = true;
    model.search_query = "ClipBox";
    model.search_cursor = 4;
    model.search_matches = 3;
    model.composer_error = Some("Send failed: agent offline");
    model.loading_older = true;

    let out_top = build_agent_chat_view(&model, 640.0, 460.0, &theme);
    assert_strict_clean("search-open-top", &out_top.draw_list, &theme);
    assert!(out_top.search_rect.is_some());
    assert!(out_top.content_height > out_top.viewport_height + 100.0);

    // Search input, search clear, scrollbar, composer, send, and waiting banner all hit-test.
    for id in [
        CHAT_SEARCH_HIT_ID,
        CHAT_SEARCH_CLEAR_HIT_ID,
        CHAT_JUMP_TERMINAL_HIT_ID,
        CHAT_SCROLLBAR_HIT_ID,
        CHAT_COMPOSER_HIT_ID,
        CHAT_SEND_HIT_ID,
    ] {
        let hb = out_top
            .draw_list
            .hit_boxes
            .iter()
            .find(|h| h.id == id)
            .unwrap_or_else(|| panic!("missing hit box '{id}'"));
        let (cx, cy) = center_of(hb.rect);
        assert_eq!(out_top.draw_list.hit_test(cx, cy), Some(id));
    }
    assert!(out_top
        .draw_list
        .texts
        .iter()
        .any(|t| t.text == "3 matches"));
    assert!(out_top
        .draw_list
        .texts
        .iter()
        .any(|t| t.text.contains("Send failed")));

    // Mid-scroll and bottom-scroll produce exact same content_height, cull off-viewport cards,
    // and maintain 0 strict audit warnings (even when cards straddle clip edges!).
    let max_scroll = (out_top.content_height - out_top.viewport_height).max(0.0);
    for frac in [0.15_f32, 0.5, 0.85, 1.0, 2.0] {
        model.scroll_offset_px = max_scroll * frac;
        let out_sc = build_agent_chat_view(&model, 640.0, 460.0, &theme);
        assert_strict_clean(&format!("scroll-{frac:.2}"), &out_sc.draw_list, &theme);
        assert!((out_sc.content_height - out_top.content_height).abs() < 1e-3);
        assert!((out_sc.viewport_height - out_top.viewport_height).abs() < 1e-3);
    }
    // Bottom-scrolled view shows the latest turn and skips the top Load Older button.
    model.scroll_offset_px = max_scroll;
    let out_bot = build_agent_chat_view(&model, 640.0, 460.0, &theme);
    assert!(!out_bot
        .draw_list
        .hit_boxes
        .iter()
        .any(|h| h.id == CHAT_LOAD_OLDER_HIT_ID));
    assert!(out_bot.draw_list.clips[0]
        .texts
        .iter()
        .any(|t| t.text.contains("Turn 21")));
}

#[test]
fn chat_view_zero_audit_warnings_across_width_sweep_and_degenerate_sizes() {
    let filters = sample_filters();
    let blocks = sample_blocks();
    let mut model = sample_model(&filters, &blocks);
    model.search_open = true;
    model.search_query = "very long query string that exceeds narrow input widths gracefully";
    model.search_cursor = 48;
    model.search_matches = 1;
    model.composer_text =
        "a very long reply typed into the inline composer 漢字🔥 that scrolls horizontally";
    model.composer_cursor = 52;

    for theme in [ThemeTokens::dark(), ThemeTokens::high_contrast()] {
        for width in [320.0_f32, 380.0, 480.0, 640.0, 860.0, 1200.0] {
            for height in [240.0_f32, 520.0, 820.0] {
                let out = build_agent_chat_view(&model, width, height, &theme);
                assert_strict_clean(&format!("sweep-{width}x{height}"), &out.draw_list, &theme);
                assert_eq!(out.viewport_height, out.list_rect[3]);
            }
        }
        // Degenerate / tiny / empty inputs never panic or emit invalid primitives.
        let empty = AgentChatModel {
            blocks: &[],
            filters: &[],
            waiting_hint: None,
            has_older_history: false,
            search_open: false,
            composer_text: "",
            composer_cursor: 0,
            ..model
        };
        for (w, h) in [
            (0.0, 0.0),
            (1.0, 1.0),
            (40.0, 32.0),
            (140.0, 100.0),
            (f32::NAN, f32::INFINITY),
        ] {
            let out = build_agent_chat_view(&empty, w, h, &theme);
            assert_strict_clean(&format!("degen-{w}x{h}"), &out.draw_list, &theme);
        }
        // Populated blocks (including Notice + abandoned cards) in narrow widths 0..=80 px
        // must never panic on clamps.
        let mut narrow_blocks = sample_blocks();
        narrow_blocks[1].abandoned = true;
        narrow_blocks[4].abandoned = true;
        let narrow_model = sample_model(&filters, &narrow_blocks);
        for w in [0.0_f32, 1.0, 12.0, 32.0, 44.0, 52.0, 80.0] {
            let out = build_agent_chat_view(&narrow_model, w, 120.0, &theme);
            assert!(out.viewport_height.is_finite());
        }
    }
}

#[test]
fn repeated_links_emit_distinct_clickable_hit_boxes_with_zero_audit_warnings() {
    let theme = ThemeTokens::dark();
    let filters = sample_filters();
    let blocks = vec![
        ChatBlock {
            id: 1,
            timestamp: "13:01".into(),
            abandoned: false,
            kind: ChatBlockKind::User {
                text: "Check https://example.com/same first".into(),
                origin: None,
            },
        },
        ChatBlock {
            id: 2,
            timestamp: "13:02".into(),
            abandoned: false,
            kind: ChatBlockKind::Assistant {
                text: "Confirmed https://example.com/same again".into(),
            },
        },
    ];
    let model = sample_model(&filters, &blocks);
    let out = build_agent_chat_view(&model, 520.0, 420.0, &theme);
    assert_strict_clean("repeated-links", &out.draw_list, &theme);

    let link_hits: Vec<&crate::UiHitBox> = out
        .draw_list
        .hit_boxes
        .iter()
        .filter(|h| crate::parse_chat_link_hit(&h.id) == Some("https://example.com/same"))
        .collect();
    assert_eq!(
        link_hits.len(),
        2,
        "both occurrences of the repeated URL must emit clickable hit boxes"
    );
    assert_ne!(link_hits[0].id, link_hits[1].id);
    for hb in link_hits {
        let (cx, cy) = center_of(hb.rect);
        let hit = out.draw_list.hit_test(cx, cy).expect("hit at link center");
        assert_eq!(
            crate::parse_chat_link_hit(hit),
            Some("https://example.com/same")
        );
    }
}

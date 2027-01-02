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
    for s in &dl.shadows {
        assert!(
            s.z >= 0.0 && s.z < 3.5,
            "{label}: shadow z={} outside [0.0, 3.5)",
            s.z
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

fn paper_light_theme() -> ThemeTokens {
    use crate::theme::Color;
    ThemeTokens {
        bg_bar: Color::rgb_hex(0xe8ebf0, 0.98),
        bg_panel: Color::rgb_hex(0xf6f7fa, 0.98),
        bg_raised: Color::rgb_hex(0xffffff, 0.98),
        bg_selected: Color::rgb_hex(0xdbe7f8, 0.96),
        bg_scrim: Color::rgb_hex(0x0f172a, 0.35),
        border_subtle: Color::rgb_hex(0xcbd5e1, 0.85),
        border_focused: Color::rgb_hex(0x2563eb, 0.92),
        border_urgent: Color::rgb_hex(0xdc2626, 0.95),
        text_primary: Color::rgb_hex(0x0f172a, 1.0),
        text_muted: Color::rgb_hex(0x475569, 1.0),
        accent: Color::rgb_hex(0x2563eb, 1.0),
        ..ThemeTokens::dark()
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
                text: "Session resumed on wt/c2ui".into(),
            },
        },
        ChatBlock {
            id: 2,
            timestamp: "13:02".into(),
            abandoned: false,
            kind: ChatBlockKind::User {
                text: "Implement 3D ClipBox in crates/glyph-compose/src/renderer/window.rs".into(),
                origin: Some("fleet".into()),
                role: ChatPromptRole::Human,
                expanded: true,
                reveal: 1.0,
            },
        },
        ChatBlock {
            id: 3,
            timestamp: "13:02".into(),
            abandoned: false,
            kind: ChatBlockKind::Thinking {
                text: "Line one of reasoning.\nLine two checking ClipBox math.\nLine three verifying z budget.".into(),
                redacted: false,
                expanded: false,
                reveal: 0.0,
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
                        reveal: 1.0,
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
                        reveal: 0.0,
                    },
                ],
                expanded: true,
                reveal: 1.0,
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
        agent_name: "stage-lane2",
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
        composer_wrap_end_affinity: false,
        composer_focused: true,
        composer_placeholder: "Message agent…",
        composer_error: None,
        has_older_history: true,
        loading_older: false,
        scroll_offset_px: 0.0,
        hovered_hit: None,
        font_px: 13.5,
        selection: None,
        copied_hit: None,
        composer_selection: None,
        composer_scroll_px: 0.0,
        composer_height_override: None,
        composer_enter_to_send: false,
        unread_below: 0,
        show_jump_latest: false,
        retry_available: false,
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
    assert!(out.draw_list.clips.len() >= 2);
    assert_eq!(out.draw_list.clips[0].rect, out.list_rect);
    assert!(out
        .draw_list
        .clips
        .iter()
        .any(|c| c.rect == out.composer_geom.text_rect));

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
        "chat:copy_block:2",
        "chat:copy_block:5",
        "chat:copy_code:5:0",
        "chat:copy_call:4:0",
        CHAT_COMPOSER_RESIZE_HIT_ID,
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

    // Markdown code block text + clickable links are rendered inside the timeline UiClipRegion.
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
    if let ChatBlockKind::Thinking {
        expanded, reveal, ..
    } = &mut blocks[2].kind
    {
        *expanded = true;
        *reveal = 1.0;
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

    for id in [
        CHAT_SEARCH_HIT_ID,
        CHAT_SEARCH_CLEAR_HIT_ID,
        CHAT_JUMP_TERMINAL_HIT_ID,
        CHAT_SCROLLBAR_HIT_ID,
        CHAT_COMPOSER_RESIZE_HIT_ID,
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

    let max_scroll = (out_top.content_height - out_top.viewport_height).max(0.0);
    for frac in [0.15_f32, 0.5, 0.85, 1.0, 2.0] {
        model.scroll_offset_px = max_scroll * frac;
        let out_sc = build_agent_chat_view(&model, 640.0, 460.0, &theme);
        assert_strict_clean(&format!("scroll-{frac:.2}"), &out_sc.draw_list, &theme);
        assert!((out_sc.content_height - out_top.content_height).abs() < 1e-3);
        assert!((out_sc.viewport_height - out_top.viewport_height).abs() < 1e-3);
    }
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
        "a very long reply typed into the inline composer 漢字🔥 that wraps cleanly across lines";
    model.composer_cursor = 52;

    for theme in [
        ThemeTokens::dark(),
        paper_light_theme(),
        ThemeTokens::high_contrast(),
    ] {
        for width in [320.0_f32, 380.0, 480.0, 640.0, 860.0, 1200.0] {
            for height in [240.0_f32, 520.0, 820.0] {
                let out = build_agent_chat_view(&model, width, height, &theme);
                assert_strict_clean(&format!("sweep-{width}x{height}"), &out.draw_list, &theme);
                assert_eq!(out.viewport_height, out.list_rect[3]);
            }
        }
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
            (100.0, 56.0),
            (140.0, 100.0),
            (f32::NAN, f32::INFINITY),
        ] {
            let out = build_agent_chat_view(&empty, w, h, &theme);
            assert_strict_clean(&format!("degen-{w}x{h}"), &out.draw_list, &theme);
            assert!(out.composer_rect.iter().all(|v| v.is_finite()));
            assert!(out.composer_geom.input_rect.iter().all(|v| v.is_finite()));
            assert!(out.composer_geom.text_rect.iter().all(|v| v.is_finite()));
        }
        let mut narrow_blocks = sample_blocks();
        narrow_blocks[1].abandoned = true;
        narrow_blocks[4].abandoned = true;
        let narrow_model = sample_model(&filters, &narrow_blocks);
        for w in [0.0_f32, 1.0, 12.0, 32.0, 44.0, 52.0, 80.0, 110.0] {
            for h in [40.0_f32, 56.0, 120.0] {
                let out = build_agent_chat_view(&narrow_model, w, h, &theme);
                assert!(out.viewport_height.is_finite());
                assert!(out.composer_rect.iter().all(|v| v.is_finite()));
                assert!(out.composer_geom.input_rect.iter().all(|v| v.is_finite()));
            }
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
                role: ChatPromptRole::Human,
                expanded: true,
                reveal: 1.0,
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

#[test]
fn prompt_roles_render_distinct_badges_and_collapsible_task_system_cards() {
    let theme = ThemeTokens::dark();
    let filters = sample_filters();
    let blocks = vec![
        ChatBlock {
            id: 10,
            timestamp: "14:00".into(),
            abandoned: false,
            kind: ChatBlockKind::User {
                text: "Human prompt body".into(),
                origin: None,
                role: ChatPromptRole::Human,
                expanded: false,
                reveal: 0.0, // Human ignores reveal and always shows full body.
            },
        },
        ChatBlock {
            id: 11,
            timestamp: "14:01".into(),
            abandoned: false,
            kind: ChatBlockKind::User {
                text: "Handing off lane 1 artifact".into(),
                origin: None,
                role: ChatPromptRole::Peer {
                    sender: Some("worker-1".into()),
                },
                expanded: false,
                reveal: 0.0, // Peer always shows full body.
            },
        },
        ChatBlock {
            id: 12,
            timestamp: "14:02".into(),
            abandoned: false,
            kind: ChatBlockKind::User {
                text: "Anonymous peer note".into(),
                origin: None,
                role: ChatPromptRole::Peer { sender: None },
                expanded: true,
                reveal: 1.0,
            },
        },
        ChatBlock {
            id: 13,
            timestamp: "14:03".into(),
            abandoned: false,
            kind: ChatBlockKind::User {
                text: "Full task output payload line 1\nline 2".into(),
                origin: None,
                role: ChatPromptRole::TaskNotification {
                    summary: "Build finished cleanly".into(),
                },
                expanded: false,
                reveal: 0.0,
            },
        },
        ChatBlock {
            id: 14,
            timestamp: "14:04".into(),
            abandoned: false,
            kind: ChatBlockKind::User {
                text: "Expanded system notice details here.".into(),
                origin: None,
                role: ChatPromptRole::System {
                    badge: None,
                    summary: "Context compacted".into(),
                },
                expanded: true,
                reveal: 1.0,
            },
        },
    ];
    let model = sample_model(&filters, &blocks);
    let out = build_agent_chat_view(&model, 720.0, 900.0, &theme);
    assert_strict_clean("prompt-roles", &out.draw_list, &theme);

    let clip_texts: Vec<&str> = out
        .draw_list
        .clips
        .iter()
        .flat_map(|c| c.texts.iter().map(|t| t.text.as_str()))
        .collect();
    assert!(clip_texts.contains(&"You"));
    assert!(clip_texts.contains(&"Human prompt body"));
    assert!(clip_texts.contains(&"Peer · worker-1"));
    assert!(clip_texts.contains(&"Handing off lane 1 artifact"));
    assert!(clip_texts.contains(&"Peer"));
    assert!(clip_texts.contains(&"TASK"));
    assert!(clip_texts.contains(&"Build finished cleanly"));
    // Collapsed TaskNotification body is skipped completely.
    assert!(!clip_texts
        .iter()
        .any(|t| t.contains("Full task output payload")));
    // Expanded System card renders pill, summary, and body text.
    assert!(clip_texts.contains(&"SYS"));
    assert!(clip_texts.contains(&"Context compacted"));
    assert!(clip_texts
        .iter()
        .any(|t| t.contains("Expanded system notice details")));

    // Toggle hit boxes exist on TaskNotification and System cards; Copy exists on Human, Peer, and expanded System.
    for id in [
        "chat:toggle_block:13",
        "chat:toggle_block:14",
        "chat:copy_block:10",
        "chat:copy_block:11",
        "chat:copy_block:12",
        "chat:copy_block:14",
    ] {
        let hb = out
            .draw_list
            .hit_boxes
            .iter()
            .find(|h| h.id == id)
            .unwrap_or_else(|| panic!("missing hit box '{id}'"));
        let (cx, cy) = center_of(hb.rect);
        assert_eq!(out.draw_list.hit_test(cx, cy), Some(id));
    }
    // Collapsed TaskNotification must not emit a copy_block hit box.
    assert!(!out
        .draw_list
        .hit_boxes
        .iter()
        .any(|h| h.id == "chat:copy_block:13"));
}

#[test]
fn smooth_reveal_scales_height_subclips_body_and_sanitizes_non_finite() {
    let theme = ThemeTokens::dark();
    let filters = sample_filters();
    let make_blocks = |rev: f32, item_rev: f32| {
        vec![
            ChatBlock {
                id: 1,
                timestamp: "15:00".into(),
                abandoned: false,
                kind: ChatBlockKind::Thinking {
                    text: "Step 1\nStep 2\nStep 3\nStep 4".into(),
                    redacted: false,
                    expanded: rev > 0.001,
                    reveal: rev,
                },
            },
            ChatBlock {
                id: 2,
                timestamp: "15:01".into(),
                abandoned: false,
                kind: ChatBlockKind::ToolGroup {
                    category: ChatToolCategory::Command,
                    calls: vec![ChatToolItem {
                        call_id: "t1".into(),
                        name: "run_cmd".into(),
                        category: ChatToolCategory::Command,
                        target: "cargo check".into(),
                        detail: "exit 0".into(),
                        status: ChatToolStatus::Ok,
                        output: Some("Finished dev profile\n0 warnings\nready".into()),
                        expanded: item_rev > 0.001,
                        reveal: item_rev,
                    }],
                    expanded: rev > 0.001,
                    reveal: rev,
                },
            },
            ChatBlock {
                id: 3,
                timestamp: "15:02".into(),
                abandoned: false,
                kind: ChatBlockKind::User {
                    text: "Task body line A\nTask body line B\nTask body line C".into(),
                    origin: None,
                    role: ChatPromptRole::TaskNotification {
                        summary: "Subtask done".into(),
                    },
                    expanded: rev > 0.001,
                    reveal: rev,
                },
            },
        ]
    };

    let b0 = make_blocks(0.0, 0.0);
    let out0 = build_agent_chat_view(&sample_model(&filters, &b0), 640.0, 800.0, &theme);
    assert_strict_clean("reveal-0", &out0.draw_list, &theme);

    let b_tiny = make_blocks(0.0005, 0.0005);
    let out_tiny = build_agent_chat_view(&sample_model(&filters, &b_tiny), 640.0, 800.0, &theme);
    assert_strict_clean("reveal-tiny", &out_tiny.draw_list, &theme);
    assert!((out_tiny.content_height - out0.content_height).abs() < 1e-4);

    // Non-finite and negative reveals sanitize cleanly to 0.0.
    for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -2.0] {
        let b_bad = make_blocks(bad, bad);
        let out_bad = build_agent_chat_view(&sample_model(&filters, &b_bad), 640.0, 800.0, &theme);
        assert_strict_clean("reveal-bad", &out_bad.draw_list, &theme);
        assert!((out_bad.content_height - out0.content_height).abs() < 1e-4);
    }

    let b_half = make_blocks(0.5, 0.5);
    let out_half = build_agent_chat_view(&sample_model(&filters, &b_half), 640.0, 800.0, &theme);
    assert_strict_clean("reveal-half", &out_half.draw_list, &theme);

    let b_full = make_blocks(1.0, 1.0);
    let out_full = build_agent_chat_view(&sample_model(&filters, &b_full), 640.0, 800.0, &theme);
    assert_strict_clean("reveal-full", &out_full.draw_list, &theme);

    // Monotonic height progression across reveal 0 -> 0.5 -> 1.0.
    assert!(out0.content_height < out_half.content_height);
    assert!(out_half.content_height < out_full.content_height);

    // Mid-reveal emits dedicated body sub-clip regions strictly inside `list_rect` with faded alpha.
    let sub_clips: Vec<&crate::UiClipRegion> = out_half
        .draw_list
        .clips
        .iter()
        .filter(|c| {
            c.rect != out_half.list_rect
                && c.rect != out_half.composer_geom.text_rect
                && c.rect[1] >= out_half.list_rect[1] - 0.5
                && c.rect[1] + c.rect[3] <= out_half.list_rect[1] + out_half.list_rect[3] + 0.5
        })
        .collect();
    assert!(
        sub_clips.len() >= 3,
        "expected sub-clips for Thinking, ToolGroup, tool item, and TaskNotification; got {}",
        sub_clips.len()
    );
    // Body alpha at reveal = 0.5 is modulated by `(0.5 * 1.15) = 0.575 < 0.7`.
    let has_faded_text = sub_clips
        .iter()
        .flat_map(|c| c.texts.iter())
        .any(|t| t.color[3] > 0.05 && t.color[3] < 0.70);
    assert!(
        has_faded_text,
        "expected alpha-modulated body text in mid-reveal sub-clips"
    );
}

#[test]
fn block_tops_selectable_lines_copy_snippets_and_bidirectional_selection() {
    let theme = ThemeTokens::dark();
    let filters = sample_filters();
    let blocks = vec![
        ChatBlock {
            id: 101,
            timestamp: "16:00".into(),
            abandoned: false,
            kind: ChatBlockKind::User {
                text: "Run this:\n```sh\necho hello\necho world\n```".into(),
                origin: None,
                role: ChatPromptRole::Human,
                expanded: true,
                reveal: 1.0,
            },
        },
        ChatBlock {
            id: 102,
            timestamp: "16:01".into(),
            abandoned: false,
            kind: ChatBlockKind::Assistant {
                text: "Result with 漢字🔥 wide glyphs.\n\n```rust\nfn main() {\n    println!(\"ok\");\n}\n```".into(),
            },
        },
        ChatBlock {
            id: 103,
            timestamp: "16:02".into(),
            abandoned: false,
            kind: ChatBlockKind::Thinking {
                text: "Thinking detail alpha\nThinking detail beta".into(),
                redacted: false,
                expanded: true,
                reveal: 1.0,
            },
        },
        ChatBlock {
            id: 104,
            timestamp: "16:03".into(),
            abandoned: false,
            kind: ChatBlockKind::ToolGroup {
                category: ChatToolCategory::Command,
                calls: vec![ChatToolItem {
                    call_id: "k1".into(),
                    name: "bash".into(),
                    category: ChatToolCategory::Command,
                    target: "cargo test -p glyph-ui".into(),
                    detail: "passed".into(),
                    status: ChatToolStatus::Ok,
                    output: Some("test result: ok. 42 passed".into()),
                    expanded: true,
                    reveal: 1.0,
                }],
                expanded: true,
                reveal: 1.0,
            },
        },
    ];

    let mut model = sample_model(&filters, &blocks);
    model.copied_hit = Some("chat:copy_code:102:0");
    let out_base = build_agent_chat_view(&model, 760.0, 960.0, &theme);
    assert_strict_clean("copy-base", &out_base.draw_list, &theme);

    // 1. Anchored block_tops match every block in exact order with strictly increasing Y.
    assert_eq!(out_base.block_tops.len(), blocks.len());
    for (i, b) in blocks.iter().enumerate() {
        assert_eq!(out_base.block_tops[i].0, b.id);
        if i > 0 {
            assert!(out_base.block_tops[i].1 > out_base.block_tops[i - 1].1);
        }
    }

    // 2. Copy snippets contain raw text without triple backticks for User & Assistant code blocks,
    //    blocks, Thinking, and ToolGroup calls.
    let snippet = |id: &str| -> &str {
        out_base
            .copy_snippets
            .iter()
            .find(|s| s.hit_id == id)
            .unwrap_or_else(|| panic!("missing copy snippet '{id}'"))
            .text
            .as_str()
    };
    assert_eq!(snippet("chat:copy_code:101:0"), "echo hello\necho world");
    assert_eq!(
        snippet("chat:copy_code:102:0"),
        "fn main() {\n    println!(\"ok\");\n}"
    );
    assert_eq!(
        snippet("chat:copy_block:103"),
        "Thinking detail alpha\nThinking detail beta"
    );
    assert!(snippet("chat:copy_call:104:0").contains("cargo test -p glyph-ui"));
    assert!(snippet("chat:copy_call:104:0").contains("42 passed"));

    // 3. `copied_hit` renders green-tinted `Copied ✓`.
    assert!(out_base.draw_list.clips[0]
        .texts
        .iter()
        .any(|t| t.text == "Copied ✓"));

    // 4. Copy button on Thinking header and Tool call row wins clicks over toggle header/row!
    for (copy_id, toggle_id) in [
        ("chat:copy_block:103", "chat:toggle_block:103"),
        ("chat:copy_call:104:0", "chat:toggle_call:104:0"),
    ] {
        let copy_hb = out_base
            .draw_list
            .hit_boxes
            .iter()
            .find(|h| h.id == copy_id)
            .unwrap_or_else(|| panic!("missing '{copy_id}'"));
        let toggle_hb = out_base
            .draw_list
            .hit_boxes
            .iter()
            .find(|h| h.id == toggle_id)
            .unwrap_or_else(|| panic!("missing '{toggle_id}'"));
        let (cx, cy) = center_of(copy_hb.rect);
        assert_eq!(out_base.draw_list.hit_test(cx, cy), Some(copy_id));
        // Clicking the left side of the header/row hits the toggle hit box.
        assert_eq!(
            out_base.draw_list.hit_test(
                toggle_hb.rect[0] + 10.0,
                toggle_hb.rect[1] + toggle_hb.rect[3] * 0.5
            ),
            Some(toggle_id)
        );
    }

    // 5. Selectable lines cover all 4 blocks with 0-based line_idx per block.
    for id in [101_u64, 102, 103, 104] {
        let block_lines: Vec<usize> = out_base
            .selectable_lines
            .iter()
            .filter(|l| l.block_id == id)
            .map(|l| l.line_idx)
            .collect();
        assert!(
            !block_lines.is_empty(),
            "block {id} missing selectable lines"
        );
        let expected: Vec<usize> = (0..block_lines.len()).collect();
        assert_eq!(block_lines, expected);
    }

    // 6. Dragging selection downward OR upward emits identical translucent accent highlight rects.
    let sel_down = ChatTextSelection {
        start: ChatTextPos {
            block_id: 102,
            line_idx: 0,
            char_col: 12, // right before "漢字🔥"
        },
        end: ChatTextPos {
            block_id: 103,
            line_idx: 1,
            char_col: 8,
        },
    };
    let sel_up = ChatTextSelection {
        start: sel_down.end,
        end: sel_down.start,
    };

    let mut m_down = model.clone();
    m_down.selection = Some(sel_down);
    let out_down = build_agent_chat_view(&m_down, 760.0, 960.0, &theme);
    assert_strict_clean("sel-down", &out_down.draw_list, &theme);

    let mut m_up = model;
    m_up.selection = Some(sel_up);
    let out_up = build_agent_chat_view(&m_up, 760.0, 960.0, &theme);
    assert_strict_clean("sel-up", &out_up.draw_list, &theme);

    let sel_rects = |out: &AgentChatOutput| -> Vec<[f32; 4]> {
        out.draw_list.clips[0]
            .rects
            .iter()
            .filter(|r| {
                (r.fill[3] - 0.30).abs() < 0.01 && (r.z - paint::Z_SELECTION_HIGHLIGHT).abs() < 1e-3
            })
            .map(|r| r.rect)
            .collect()
    };
    let rects_down = sel_rects(&out_down);
    let rects_up = sel_rects(&out_up);
    assert!(
        rects_down.len() >= 4,
        "expected multi-line selection highlight rects across blocks 102..103, got {:?}",
        rects_down
    );
    assert_eq!(
        rects_down, rects_up,
        "upward and downward drags must paint identically"
    );
}

#[test]
fn multiline_composer_autogrows_wraps_scrolls_selects_resizes_and_hints_shortcut() {
    let theme = ThemeTokens::dark();
    let filters = sample_filters();
    let blocks = sample_blocks();

    // 1. Single-line vs multi-line auto-grow up to 6 lines + internal scrollbar beyond 6 lines.
    let mut m1 = sample_model(&filters, &blocks);
    m1.composer_text = "one line";
    let out1 = build_agent_chat_view(&m1, 640.0, 600.0, &theme);
    assert_strict_clean("composer-1line", &out1.draw_list, &theme);

    let mut m4 = sample_model(&filters, &blocks);
    m4.composer_text = "line 1\nline 2\nline 3\n"; // trailing \n preserves empty 4th line!
    m4.composer_cursor = m4.composer_text.chars().count();
    m4.composer_selection = Some((2, 16));
    let out4 = build_agent_chat_view(&m4, 640.0, 600.0, &theme);
    assert_strict_clean("composer-4lines", &out4.draw_list, &theme);
    assert!(out4.composer_rect[3] > out1.composer_rect[3] + 20.0);
    assert!(
        (out4.composer_geom.content_height - 4.0 * out4.composer_geom.line_h).abs() < 1e-3,
        "trailing newline must preserve empty trailing line"
    );

    let mut m10 = sample_model(&filters, &blocks);
    m10.composer_text = "l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\nl9\nl10";
    m10.composer_cursor = 20;
    m10.composer_scroll_px = 34.0;
    let out10 = build_agent_chat_view(&m10, 640.0, 600.0, &theme);
    assert_strict_clean("composer-10lines", &out10.draw_list, &theme);
    assert!(out10.composer_geom.content_height > out10.composer_geom.viewport_height + 20.0);
    // Internal slim 3px scrollbar thumb painted on right inner edge of input box.
    assert!(out10.draw_list.rects.iter().any(|r| {
        (r.rect[2] - 3.0).abs() < 0.1
            && r.rect[0] > out10.composer_geom.text_rect[0] + out10.composer_geom.text_rect[2] - 2.0
    }));

    // 2. composer_height_override clamps cleanly and keeps list >= 48px when total_h >= 120px.
    let mut mov = sample_model(&filters, &blocks);
    mov.composer_height_override = Some(900.0);
    let out_ov = build_agent_chat_view(&mov, 640.0, 140.0, &theme);
    assert_strict_clean("composer-override-tight", &out_ov.draw_list, &theme);
    assert!(
        out_ov.list_rect[3] >= 48.0,
        "list must retain >= 48px when total_h >= 120px, got {}",
        out_ov.list_rect[3]
    );
    assert!(out_ov.composer_rect[3] <= 140.0 * 0.55 + 0.5);

    // 3. Shortcut hint on Send button adapts to composer_enter_to_send and width.
    let expected_mod_label = if cfg!(target_os = "macos") {
        "Send ⌘↵"
    } else {
        "Send ⌃↵"
    };
    assert!(out1
        .draw_list
        .texts
        .iter()
        .any(|t| t.text == expected_mod_label));

    let mut m_enter = sample_model(&filters, &blocks);
    m_enter.composer_enter_to_send = true;
    let out_enter = build_agent_chat_view(&m_enter, 640.0, 600.0, &theme);
    assert_strict_clean("composer-enter-send", &out_enter.draw_list, &theme);
    assert!(out_enter.draw_list.texts.iter().any(|t| t.text == "Send ↵"));

    let out_narrow = build_agent_chat_view(&m_enter, 260.0, 600.0, &theme);
    assert_strict_clean("composer-narrow-send", &out_narrow.draw_list, &theme);
    assert!(out_narrow.draw_list.texts.iter().any(|t| t.text == "Send"));
}

#[test]
fn floating_jump_latest_pill_wins_hits_and_never_triggers_overlap_across_scroll_sweep() {
    let theme = ThemeTokens::dark();
    let filters = sample_filters();
    let mut blocks = sample_blocks();
    for i in 20..36 {
        blocks.push(ChatBlock {
            id: i,
            timestamp: "17:00".into(),
            abandoned: false,
            kind: if i % 2 == 0 {
                ChatBlockKind::ToolGroup {
                    category: ChatToolCategory::Edit,
                    calls: vec![ChatToolItem {
                        call_id: format!("c{i}"),
                        name: "edit_file".into(),
                        category: ChatToolCategory::Edit,
                        target: format!("src/mod_{i}.rs"),
                        detail: "+10 / -2".into(),
                        status: ChatToolStatus::Ok,
                        output: Some("ok".into()),
                        expanded: true,
                        reveal: 1.0,
                    }],
                    expanded: true,
                    reveal: 1.0,
                }
            } else {
                ChatBlockKind::Assistant {
                    text: format!("Check https://example.com/item/{i} and review diff."),
                }
            },
        });
    }

    let mut model = sample_model(&filters, &blocks);
    model.show_jump_latest = true;
    model.unread_below = 5;

    let out0 = build_agent_chat_view(&model, 640.0, 460.0, &theme);
    assert_strict_clean("jump-pill-0", &out0.draw_list, &theme);
    assert!(!out0.draw_list.shadows.is_empty());
    assert!(out0.draw_list.texts.iter().any(|t| t.text == "↓ 5 new"));

    let max_scroll = (out0.content_height - out0.viewport_height).max(0.0);
    // Sweep 25 scroll positions so toggle headers, tool rows, copy chips, and links pass directly
    // behind the floating pill; every single frame must pass strict audit and hit-test the pill!
    for step in 0..=24 {
        model.scroll_offset_px = max_scroll * (step as f32 / 24.0);
        model.unread_below = if step % 3 == 0 { 0 } else { step };
        let out = build_agent_chat_view(&model, 640.0, 460.0, &theme);
        assert_strict_clean(&format!("jump-pill-step-{step}"), &out.draw_list, &theme);

        let pill_hb = out
            .draw_list
            .hit_boxes
            .iter()
            .find(|h| h.id == CHAT_JUMP_LATEST_HIT_ID)
            .expect("floating jump pill hit box missing");
        let (cx, cy) = center_of(pill_hb.rect);
        assert_eq!(
            out.draw_list.hit_test(cx, cy),
            Some(CHAT_JUMP_LATEST_HIT_ID),
            "floating jump pill must win clicks over timeline blocks underneath at step {step}"
        );
        if model.unread_below == 0 {
            assert!(out.draw_list.texts.iter().any(|t| t.text == "↓ Latest"));
        }
    }

    // Hidden when list viewport is too small (< 52px tall or < 120px wide).
    let out_small_w = build_agent_chat_view(&model, 110.0, 300.0, &theme);
    assert!(!out_small_w
        .draw_list
        .hit_boxes
        .iter()
        .any(|h| h.id == CHAT_JUMP_LATEST_HIT_ID));
    let out_small_h = build_agent_chat_view(&model, 640.0, 90.0, &theme);
    assert!(!out_small_h
        .draw_list
        .hit_boxes
        .iter()
        .any(|h| h.id == CHAT_JUMP_LATEST_HIT_ID));
}

#[test]
fn scrolled_selection_alignment_detail_only_tool_and_cjk_composer_wrapping() {
    let theme = ThemeTokens::dark();
    let filters = sample_filters();
    let blocks = vec![
        ChatBlock {
            id: 1,
            timestamp: "18:00".into(),
            abandoned: false,
            kind: ChatBlockKind::Assistant {
                text: "# Top Heading\n\nParagraph one.\n\nParagraph two.\n\n```rust\nlet a = 1;\nlet b = 2;\nlet c = 3;\n```\n\nFinal visible line target.".into(),
            },
        },
        ChatBlock {
            id: 2,
            timestamp: "18:01".into(),
            abandoned: false,
            kind: ChatBlockKind::ToolGroup {
                category: ChatToolCategory::Search,
                calls: vec![ChatToolItem {
                    call_id: "s1".into(),
                    name: "rg".into(),
                    category: ChatToolCategory::Search,
                    target: "rg pattern".into(),
                    detail: "crates/glyph-ui/src/chat.rs:42".into(),
                    status: ChatToolStatus::Ok,
                    output: None,
                    expanded: true,
                    reveal: 1.0,
                }],
                expanded: true,
                reveal: 1.0,
            },
        },
        ChatBlock {
            id: 3,
            timestamp: "18:02".into(),
            abandoned: false,
            kind: ChatBlockKind::User {
                text: "Fallback summary line\nSecond detail line".into(),
                origin: None,
                role: ChatPromptRole::TaskNotification {
                    summary: String::new(),
                },
                expanded: false,
                reveal: 0.0,
            },
        },
    ];

    let mut model = sample_model(&filters, &blocks);
    model.composer_text = "こんにちは世界 🔥🚀 wrapping test\nsecond line 漢字";
    model.composer_cursor = 14;
    model.composer_selection = Some((2, 22));

    let out_full = build_agent_chat_view(&model, 520.0, 700.0, &theme);
    assert_strict_clean("cjk-composer-full", &out_full.draw_list, &theme);

    // Detail-only expanded tool item shows detail drawer and emits copy_call snippet.
    assert!(out_full
        .copy_snippets
        .iter()
        .any(|s| s.hit_id == "chat:copy_call:2:0" && s.text.contains("chat.rs:42")));
    // Empty summary on TaskNotification falls back to first non-empty line of text.
    assert!(out_full.draw_list.clips[0]
        .texts
        .iter()
        .any(|t| t.text == "Fallback summary line"));

    // Select the very last line of block 1, then scroll partway down block 1 so earlier markdown
    // items are culled; selection highlight rect must still align with that exact line's screen Y!
    let last_b1 = out_full
        .selectable_lines
        .iter()
        .rfind(|l| l.block_id == 1)
        .expect("block 1 selectable line")
        .clone();
    assert!(last_b1.text.contains("Final visible line target"));

    model.selection = Some(ChatTextSelection {
        start: ChatTextPos {
            block_id: 1,
            line_idx: last_b1.line_idx,
            char_col: 0,
        },
        end: ChatTextPos {
            block_id: 1,
            line_idx: last_b1.line_idx,
            char_col: 10,
        },
    });
    let scroll = (last_b1.content_y - 36.0).max(0.0);
    model.scroll_offset_px = scroll;
    let out_scrolled = build_agent_chat_view(&model, 520.0, 320.0, &theme);
    assert_strict_clean("scrolled-selection", &out_scrolled.draw_list, &theme);

    let expected_screen_y = out_scrolled.list_rect[1] + last_b1.content_y - scroll;
    let sel_rect = out_scrolled.draw_list.clips[0]
        .rects
        .iter()
        .find(|r| {
            (r.fill[3] - 0.30).abs() < 0.01 && (r.z - paint::Z_SELECTION_HIGHLIGHT).abs() < 1e-3
        })
        .expect("selection rect must be painted after earlier markdown items are culled");
    assert!(
        (sel_rect.rect[1] - expected_screen_y).abs() < 0.5,
        "expected selection rect y={expected_screen_y}, got {}",
        sel_rect.rect[1]
    );
}

#[test]
fn composer_wrap_end_affinity_and_selectable_line_joins_preserve_soft_wraps() {
    let theme = ThemeTokens::default();
    let filters = sample_filters();

    // D3: soft-wrapped composer caret at seam paints on line 0 when `composer_wrap_end_affinity` is true.
    let mut editor = crate::MultilineTextInput::new();
    let _ = editor.insert_str("alpha beta gamma delta epsilon zeta");
    let probe = build_agent_chat_view(&sample_model(&filters, &[]), 220.0, 300.0, &theme);
    let max_cols = probe.composer_geom.max_cols.max(1);
    assert!(editor.wrap_lines(max_cols).len() >= 2);
    let _ = editor.move_doc_start(false);
    let _ = editor.move_line_end(max_cols, false);
    assert!(editor.wrap_end_affinity());
    let (ed_line, _) = editor.caret_visual_pos(max_cols);
    assert_eq!(ed_line, 0, "End on first soft-wrapped line stays on line 0");

    let mut m_end = sample_model(&filters, &[]);
    m_end.composer_text = editor.as_str();
    m_end.composer_cursor = editor.cursor_chars();
    m_end.composer_wrap_end_affinity = editor.wrap_end_affinity();
    m_end.composer_focused = true;
    let out_end = build_agent_chat_view(&m_end, 220.0, 300.0, &theme);
    let mut m_next = m_end.clone();
    m_next.composer_wrap_end_affinity = false;
    let out_next = build_agent_chat_view(&m_next, 220.0, 300.0, &theme);

    let find_caret = |out: &AgentChatOutput| {
        out.draw_list
            .clips
            .iter()
            .flat_map(|c| c.rects.iter())
            .find(|r| (r.rect[2] - 1.5).abs() < 0.1 && (r.z - paint::Z_COMPOSER_CARET).abs() < 1e-3)
            .expect("painted composer caret rect")
            .rect
    };
    let caret_end = find_caret(&out_end);
    let caret_next = find_caret(&out_next);
    assert!(
        caret_next[1] >= caret_end[1] + out_end.composer_geom.line_h - 1.0,
        "affinity=true must paint caret on line 0 (y={}), affinity=false on line 1 (y={})",
        caret_end[1],
        caret_next[1]
    );
    assert!(
        caret_end[0] > caret_next[0] + out_end.composer_geom.char_advance * 3.0,
        "affinity=true caret must be at end of line 0 (x={}) vs line 1 start (x={})",
        caret_end[0],
        caret_next[0]
    );

    // D4: wrapped code fence emits ChatLineJoin::None; word-wrapped prose emits ChatLineJoin::Space.
    let long_cmd = "cargo test --workspace --all-targets -- --nocapture --test-threads=1 --exact some_very_long_command_flag_value_that_must_wrap_across_multiple_visual_lines_without_newlines";
    let long_prose = "This is a deliberately long prose paragraph that wraps smoothly across multiple visual lines so copying it restores spaces instead of hard newlines.";
    let blocks = vec![ChatBlock {
        id: 1,
        timestamp: "10:00".into(),
        abandoned: false,
        kind: ChatBlockKind::Assistant {
            text: format!("{long_prose}\n\n```sh\n{long_cmd}\n```"),
        },
    }];
    let m_join = sample_model(&filters, &blocks);
    let out_join = build_agent_chat_view(&m_join, 360.0, 600.0, &theme);
    assert!(
        out_join
            .selectable_lines
            .iter()
            .any(|l| l.join_prev == ChatLineJoin::Space),
        "word-wrapped prose must emit ChatLineJoin::Space"
    );
    assert!(
        out_join
            .selectable_lines
            .iter()
            .any(|l| l.join_prev == ChatLineJoin::None),
        "hard-wrapped code fence must emit ChatLineJoin::None"
    );
}

#[test]
fn gfm_table_wraps_multi_column_and_stacks_on_narrow_panes_with_zero_overflow_across_themes() {
    let filters = sample_filters();
    let table_md = "\
| Crate | Role | Status | Reference |
| :--- | :---: | ---: | :--- |
| `glyph-ui` | **Markdown** & *tables* | 100% | [chat.rs](https://example.org/chat) |
| `fleet-client` | Transcript folding with longer description text that wraps | OK | `transcript_fold.rs` |
";
    let blocks = vec![ChatBlock {
        id: 501,
        timestamp: "19:00".into(),
        abandoned: false,
        kind: ChatBlockKind::Assistant {
            text: table_md.into(),
        },
    }];
    let model = sample_model(&filters, &blocks);

    for (tname, theme) in [
        ("dark", ThemeTokens::dark()),
        ("light", paper_light_theme()),
        ("high_contrast", ThemeTokens::high_contrast()),
    ] {
        for width in [200.0_f32, 300.0, 480.0, 760.0] {
            let out = build_agent_chat_view(&model, width, 720.0, &theme);
            assert_strict_clean(&format!("table-{tname}-{width}"), &out.draw_list, &theme);

            let clip_text: String = out
                .draw_list
                .clips
                .iter()
                .flat_map(|c| c.texts.iter().map(|t| t.text.as_str()))
                .collect::<Vec<_>>()
                .join(" ");
            // Zero dropped columns at ANY width (grid on wide, stacked card-rows on narrow).
            for must_contain in [
                "glyph-ui",
                "Markdown",
                "100%",
                "chat.rs",
                "fleet-client",
                "OK",
            ] {
                assert!(
                    clip_text.contains(must_contain),
                    "table-{tname}-{width} missing '{must_contain}' in: {clip_text}"
                );
            }
            // Clickable link inside table cell emits a real hit box.
            assert!(
                out.draw_list
                    .hit_boxes
                    .iter()
                    .any(|h| parse_chat_link_hit(&h.id) == Some("https://example.org/chat")),
                "table-{tname}-{width} missing clickable cell link"
            );
            // Every inline code pill, rect, and painted text run stays inside the card right edge.
            for r in &out.draw_list.clips[0].rects {
                assert!(
                    r.rect[0] + r.rect[2] <= width + 0.5,
                    "table-{tname}-{width} rect overflowed right edge: {:?}",
                    r.rect
                );
            }
            for txt in &out.draw_list.clips[0].texts {
                let right = if let Some(mw) = txt.max_width {
                    txt.pos[0] + mw
                } else {
                    txt.pos[0] + theme.text_width(&txt.text, txt.font_px)
                };
                assert!(
                    right <= width + 1.5,
                    "table-{tname}-{width} text {:?} overflowed right edge (right={right}, w={width})",
                    txt.text
                );
            }
        }
    }
}

#[test]
fn styled_runs_emit_bold_italic_text_style_and_clamp_inline_code_pills() {
    let theme = ThemeTokens::dark();
    let filters = sample_filters();
    let blocks = vec![ChatBlock {
        id: 601,
        timestamp: "19:10".into(),
        abandoned: false,
        kind: ChatBlockKind::Assistant {
            text: "Check **bold** and *italic* and ***both*** and `tail_code`".into(),
        },
    }];
    let model = sample_model(&filters, &blocks);
    let out = build_agent_chat_view(&model, 520.0, 420.0, &theme);
    assert_strict_clean("styled-runs", &out.draw_list, &theme);

    let texts = &out.draw_list.clips[0].texts;
    assert!(texts.iter().any(|t| {
        t.text == "bold"
            && t.style
                .is_some_and(|s| s.weight == crate::FontWeight::Bold && !s.italic)
    }));
    assert!(texts.iter().any(|t| {
        t.text == "italic"
            && t.style
                .is_some_and(|s| s.weight == crate::FontWeight::Regular && s.italic)
    }));
    assert!(texts.iter().any(|t| {
        t.text == "both"
            && t.style
                .is_some_and(|s| s.weight == crate::FontWeight::Bold && s.italic)
    }));
    assert!(texts.iter().any(|t| t.text == "tail_code"));
}

#[test]
fn wrapped_filter_chips_retry_chip_redacted_thinking_and_reconciler_badge() {
    let theme = ThemeTokens::dark();
    let filters: Vec<ChatFilterChip> = [
        ("all", "All", 0, true),
        ("talk", "Talk", 4, true),
        ("fleet", "Fleet", 2, true),
        ("sys", "Sys", 3, true),
        ("think", "Think", 1, true),
        ("tools", "Tools", 9, true),
        ("read", "Reads", 5, true),
        ("edit", "Edits", 2, true),
        ("command", "Commands", 2, true),
    ]
    .into_iter()
    .map(|(id, label, count, active)| ChatFilterChip {
        id: id.into(),
        label: label.into(),
        count,
        active,
    })
    .collect();
    let blocks = vec![
        ChatBlock {
            id: 701,
            timestamp: "19:20".into(),
            abandoned: false,
            kind: ChatBlockKind::Thinking {
                text: "[redacted thinking]".into(),
                redacted: true,
                expanded: false,
                reveal: 0.0,
            },
        },
        ChatBlock {
            id: 702,
            timestamp: "19:21".into(),
            abandoned: false,
            kind: ChatBlockKind::User {
                text: "[from reconciler@hub-1] Check-in: task budget".into(),
                origin: Some("system".into()),
                role: ChatPromptRole::System {
                    badge: Some("SYS · reconciler".into()),
                    summary: "Check-in: task budget".into(),
                },
                expanded: false,
                reveal: 0.0,
            },
        },
    ];
    let mut model = sample_model(&filters, &blocks);
    model.connection_label = "ERR";
    model.retry_available = true;

    let out = build_agent_chat_view(&model, 420.0, 560.0, &theme);
    assert_strict_clean("filters-retry-redacted-reconciler", &out.draw_list, &theme);

    // All 9 filter chips wrap onto 2 rows with zero dropped chips!
    let filter_ys: Vec<f32> = out
        .draw_list
        .hit_boxes
        .iter()
        .filter(|h| h.id.starts_with(CHAT_FILTER_HIT_PREFIX))
        .map(|h| h.rect[1])
        .collect();
    assert_eq!(
        filter_ys.len(),
        9,
        "all 9 filter chips must remain reachable at 420px"
    );
    let min_y = filter_ys.iter().copied().fold(f32::INFINITY, f32::min);
    let max_y = filter_ys.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    assert!(
        max_y - min_y >= 18.0,
        "expected 2 filter chip rows at width 420px, got y range {min_y}..{max_y}"
    );

    // Retry chip is clickable in header.
    let retry_hb = out
        .draw_list
        .hit_boxes
        .iter()
        .find(|h| h.id == CHAT_RETRY_HIT_ID)
        .expect("CHAT_RETRY_HIT_ID missing");
    let (rx, ry) = center_of(retry_hb.rect);
    assert_eq!(out.draw_list.hit_test(rx, ry), Some(CHAT_RETRY_HIT_ID));

    // Redacted thinking renders compact pill with NO toggle hit box.
    assert!(!out
        .draw_list
        .hit_boxes
        .iter()
        .any(|h| h.id == "chat:toggle_block:701"));
    let clip_texts: Vec<&str> = out.draw_list.clips[0]
        .texts
        .iter()
        .map(|t| t.text.as_str())
        .collect();
    assert!(clip_texts.contains(&"Thinking (redacted)"));
    assert!(clip_texts.contains(&"SYS · reconciler"));
}

#[test]
fn markdown_cache_reuses_measured_blocks_across_scroll_and_invalidates_on_resize_or_edit() {
    let theme = ThemeTokens::dark();
    let filters = sample_filters();
    let mut blocks = sample_blocks();
    let mut model = sample_model(&filters, &blocks);
    let mut cache = ChatMarkdownCache::new();

    let out1 = build_agent_chat_view_cached(&model, 640.0, 500.0, &theme, &mut cache);
    let out_uncached = build_agent_chat_view(&model, 640.0, 500.0, &theme);
    assert_eq!(
        out1.draw_list, out_uncached.draw_list,
        "cached and uncached draw lists must match identically"
    );
    let (hits1, misses1) = cache.stats();
    assert_eq!(hits1, 0);
    assert!(
        misses1 >= 2,
        "expected initial misses for user + assistant blocks"
    );

    // Scrolling reuses 100% of cached Markdown blocks with zero new misses.
    model.scroll_offset_px = 40.0;
    let out2 = build_agent_chat_view_cached(&model, 640.0, 500.0, &theme, &mut cache);
    let (hits2, misses2) = cache.stats();
    assert_eq!(misses2, misses1);
    assert_eq!(hits2, misses1);
    assert!((out1.content_height - out2.content_height).abs() < 1e-3);

    // Resizing width invalidates cached layout and re-measures.
    let _out3 = build_agent_chat_view_cached(&model, 420.0, 500.0, &theme, &mut cache);
    let (_, misses3) = cache.stats();
    assert!(misses3 > misses2);

    // Streaming token update on an existing block invalidates only that block.
    if let ChatBlockKind::Assistant { text } = &mut blocks[4].kind {
        text.push_str("\n\nStreamed paragraph.");
    }
    let model_edited = sample_model(&filters, &blocks);
    let _out4 = build_agent_chat_view_cached(&model_edited, 420.0, 500.0, &theme, &mut cache);
    let (hits4, misses4) = cache.stats();
    assert_eq!(misses4, misses3 + 1);
    assert!(hits4 > hits2);
}

#[test]
fn grid_table_selection_highlight_matches_painted_cell_coordinates() {
    let theme = ThemeTokens::dark();
    let filters = sample_filters();
    let blocks = vec![ChatBlock {
        id: 801,
        timestamp: "19:30".into(),
        abandoned: false,
        kind: ChatBlockKind::Assistant {
            text: "| Name | Value |\n|---|--:|\n| alpha | 12345 |".into(),
        },
    }];
    let base_model = sample_model(&filters, &blocks);
    let base_out = build_agent_chat_view(&base_model, 640.0, 420.0, &theme);

    let cell_line = base_out
        .selectable_lines
        .iter()
        .find(|l| l.text == "12345")
        .expect("right-aligned cell '12345' must have its own selectable line");
    let painted_12345 = base_out.draw_list.clips[0]
        .texts
        .iter()
        .find(|t| t.text == "12345")
        .expect("painted '12345' text");

    let mut sel_model = base_model.clone();
    sel_model.selection = Some(ChatTextSelection {
        start: ChatTextPos {
            block_id: cell_line.block_id,
            line_idx: cell_line.line_idx,
            char_col: 0,
        },
        end: ChatTextPos {
            block_id: cell_line.block_id,
            line_idx: cell_line.line_idx,
            char_col: 5,
        },
    });
    let sel_out = build_agent_chat_view(&sel_model, 640.0, 420.0, &theme);
    assert_strict_clean("table-grid-selection", &sel_out.draw_list, &theme);

    let sel_rect = sel_out.draw_list.clips[0]
        .rects
        .iter()
        .find(|r| {
            (r.fill[3] - 0.30).abs() < 0.01 && (r.z - paint::Z_SELECTION_HIGHLIGHT).abs() < 1e-3
        })
        .expect("selection highlight rect for '12345'")
        .rect;

    assert!(
        (sel_rect[0] - painted_12345.pos[0]).abs() < 1.0,
        "highlight x ({}) must match painted right-aligned cell x ({})",
        sel_rect[0],
        painted_12345.pos[0]
    );
    assert!(
        painted_12345.pos[1] >= sel_rect[1] - 0.5
            && painted_12345.pos[1] + painted_12345.font_px <= sel_rect[1] + sel_rect[3] + 0.5,
        "painted cell vertical span ({}..{}) must lie inside highlight band ({}..{})",
        painted_12345.pos[1],
        painted_12345.pos[1] + painted_12345.font_px,
        sel_rect[1],
        sel_rect[1] + sel_rect[3]
    );
    assert!(
        sel_rect[2] >= cell_line.char_advance * 4.5,
        "highlight width ({}) must cover all 5 characters",
        sel_rect[2]
    );
}

#[test]
fn full_14_filter_chips_all_reachable_at_420px_and_explicit_overflow_pill_when_cramped() {
    let theme = ThemeTokens::dark();
    let full_14: Vec<ChatFilterChip> = [
        ("all", "All", 20),
        ("talk", "Talk", 4),
        ("fleet", "Fleet", 2),
        ("sys", "Sys", 3),
        ("think", "Think", 1),
        ("tools", "Tools", 10),
        ("read", "Reads", 2),
        ("edit", "Edits", 1),
        ("write", "Writes", 1),
        ("command", "Commands", 2),
        ("search", "Searches", 1),
        ("agent", "Agents", 1),
        ("web", "Web", 1),
        ("other", "Misc", 1),
    ]
    .into_iter()
    .map(|(id, label, count)| ChatFilterChip {
        id: id.into(),
        label: label.into(),
        count,
        active: true,
    })
    .collect();
    assert_eq!(ChatToolCategory::Other.label(), "Misc");

    let model = sample_model(&full_14, &[]);
    let out_420 = build_agent_chat_view(&model, 420.0, 560.0, &theme);
    assert_strict_clean("filters-14-at-420", &out_420.draw_list, &theme);
    let hits_420 = out_420
        .draw_list
        .hit_boxes
        .iter()
        .filter(|h| h.id.starts_with(CHAT_FILTER_HIT_PREFIX))
        .count();
    assert_eq!(
        hits_420, 14,
        "all 14 filter chips must be reachable at 420px (zero silently dropped)"
    );

    // On an ultra-narrow & short pane where 4 rows cannot hold all 14 chips, an explicit `+N`
    // overflow pill must render cleanly and account for every hidden chip.
    let out_cramped = build_agent_chat_view(&model, 220.0, 240.0, &theme);
    assert_strict_clean("filters-14-cramped", &out_cramped.draw_list, &theme);
    let hits_cramped = out_cramped
        .draw_list
        .hit_boxes
        .iter()
        .filter(|h| h.id.starts_with(CHAT_FILTER_HIT_PREFIX))
        .count();
    assert!(
        hits_cramped < 14,
        "cramped 220x240 pane should exercise filter overflow"
    );
    let expected_badge = format!("+{}", 14 - hits_cramped);
    assert!(
        out_cramped
            .draw_list
            .texts
            .iter()
            .any(|t| t.text == expected_badge),
        "cramped pane must paint explicit overflow badge {expected_badge:?}"
    );
}

use super::layout::CONTENT_PAD;
use super::*;
use crate::draw::UiDrawList;
use crate::links::LinkKind;
use crate::theme::ThemeTokens;
use crate::validate_draw_list;

#[test]
fn parser_strips_html_comments_and_splits_h2_sections() {
    let md = "\
# Doc Title

<!-- leading comment -->

## Overview & Groups

Hello **Stage** with `Mod+K` and [docs](https://example.com).

<!-- BEGIN:stage-cli -->
| Flag | Description |
|---|---|
| `--stage-ns` | Namespace with \\| escaped pipe |
<!-- END:stage-cli -->

<!-- multi-line
comment
to strip -->

## Code & Rules

```sh
echo <!-- kept inside code -->
```

---

- First item
  - Nested item
1. Numbered item
";
    let sections = parse_guide_markdown(md);
    assert_eq!(sections.len(), 2);
    assert_eq!(sections[0].id, "overview-groups");
    assert_eq!(sections[0].title, "Overview & Groups");
    assert!(matches!(
        &sections[0].blocks[0],
        GuideBlock::Paragraph(s) if s == "Hello Stage with Mod+K and docs."
    ));
    assert_eq!(sections[0].block_links[0].len(), 1);
    assert_eq!(
        sections[0].block_links[0][0].target,
        LinkKind::WebUrl("https://example.com".to_owned())
    );
    match &sections[0].blocks[1] {
        GuideBlock::Table { headers, rows } => {
            assert_eq!(headers, &["Flag", "Description"]);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0][0], "--stage-ns");
            assert_eq!(rows[0][1], "Namespace with | escaped pipe");
        }
        other => panic!("expected table, got {other:?}"),
    }

    assert_eq!(sections[1].id, "code-rules");
    match &sections[1].blocks[0] {
        GuideBlock::CodeBlock { lang, lines } => {
            assert_eq!(lang, "sh");
            assert_eq!(lines, &["echo <!-- kept inside code -->"]);
        }
        other => panic!("expected code block, got {other:?}"),
    }
    assert!(matches!(sections[1].blocks[1], GuideBlock::Rule));
    assert!(matches!(
        &sections[1].blocks[2],
        GuideBlock::Bullet { marker, indent: 0, text } if marker == "•" && text == "First item"
    ));
    assert!(matches!(
        &sections[1].blocks[3],
        GuideBlock::Bullet { marker, indent: 1, text } if marker == "•" && text == "Nested item"
    ));
    assert!(matches!(
        &sections[1].blocks[4],
        GuideBlock::Bullet { marker, indent: 0, text } if marker == "1." && text == "Numbered item"
    ));

    let joined = format!("{:?}", sections[0]);
    assert!(!joined.contains("BEGIN:stage-cli"));
    assert!(!joined.contains("multi-line"));
}

#[test]
fn clean_inline_markdown_handles_unclosed_markers_and_utf8() {
    assert_eq!(
        clean_inline_markdown("Unclosed `tick and **bold with ⌘🚀日本語"),
        "Unclosed `tick and **bold with ⌘🚀日本語"
    );
    assert_eq!(
        clean_inline_markdown("**Super+→** and `stagectl` — ok"),
        "Super+→ and stagectl — ok"
    );
}

#[test]
fn wrap_chars_never_splits_multibyte_utf8() {
    let sample = "日本語テキスト🚀🚀🚀——Super+←→↑↓_superlongunbroken🚀token";
    for width in [1, 3, 5, 10, 24] {
        let wrapped = wrap_chars(sample, width);
        assert!(!wrapped.is_empty());
        for line in &wrapped {
            assert!(line.chars().count() <= width, "width={width}: {line:?}");
        }
    }
}

#[test]
fn prose_only_markdown_without_h2_collects_into_overview_section() {
    let md = "# Standalone Guide\n\nFirst paragraph.\n\nSecond paragraph.\n";
    let sections = parse_guide_markdown(md);
    assert_eq!(sections.len(), 1);
    assert_eq!(sections[0].id, "overview");
    assert_eq!(sections[0].title, "Overview");
    assert_eq!(
        sections[0].blocks,
        vec![
            GuideBlock::Paragraph("First paragraph.".to_owned()),
            GuideBlock::Paragraph("Second paragraph.".to_owned()),
        ]
    );
}

#[test]
fn single_pane_file_viewer_back_button_focus_line_and_clickable_links_validate() {
    let theme = ThemeTokens::dark();
    let src = "fn main() {\n    // See https://example.org/docs\n    println!(\"ok\");\n}\n";
    let w = guide_content_width_px_for(GUIDE_DEFAULT_SIZE, false);
    let (sections, lines) =
        layout_document(DocumentMode::PlainText, "main.rs", src, w, theme.font_px);
    let model = GuideModel {
        window_title: "main.rs".to_owned(),
        subtitle: "workstation:/repo/src/main.rs".to_owned(),
        show_sidebar: None, // Auto-hidden because sections.len() == 1
        can_go_back: true,
        focus_line: Some(2),
        tabs: vec![GuideTabItem {
            id: sections[0].id.clone(),
            title: sections[0].title.clone(),
            active: true,
            match_count: None,
        }],
        active_title: "main.rs".to_owned(),
        active_index: 0,
        section_count: 1,
        lines,
        ..GuideModel::default()
    };
    assert!(!model.sidebar_visible());
    let dl = build_guide(&model, GUIDE_DEFAULT_SIZE, &theme);
    validate_draw_list(&dl).expect("valid plain-text file viewer draw list");

    assert!(dl.hit_boxes.iter().any(|h| h.id == "guide:nav:back"));
    assert!(!dl.hit_boxes.iter().any(|h| h.id.starts_with("guide:tab:")));
    assert!(dl.hit_boxes.iter().any(|h| h.id == "guide:link:0"));
    assert_eq!(parse_guide_link_hit("guide:link:0"), Some(0));

    let links = guide_rendered_links(&model, GUIDE_DEFAULT_SIZE);
    assert_eq!(links.len(), 1);
    assert_eq!(
        guide_link_at(&model, GUIDE_DEFAULT_SIZE, 0)
            .expect("link 0")
            .target,
        LinkKind::WebUrl("https://example.org/docs".to_owned())
    );

    // On tiny windows where `build_guide` draws zero line rows, link enumeration stays empty.
    assert!(guide_rendered_links(&model, (100.0, 100.0)).is_empty());
    assert!(guide_link_at(&model, (100.0, 100.0), 0).is_none());
    assert!(guide_rendered_links(&model, (400.0, 140.0)).is_empty());
}

#[test]
fn char_aspect_scales_link_underlines_and_hit_boxes_subpixel_exact() {
    let theme = ThemeTokens::dark();
    let md = "## Links\n\n\
              Open [Guide](docs/stage.md) and https://example.org/docs now.\n\n\
              - Bullet with [Rust](https://rust-lang.org) link.\n\n\
              ```\n\
              stagectl viewer open crates/glyph-ui/src/links.rs --line 240\n\
              ```\n";
    let w = guide_content_width_px_for(GUIDE_DEFAULT_SIZE, false);
    let (sections, lines) =
        layout_document(DocumentMode::Markdown, "test.md", md, w, theme.font_px);

    let build_with_aspect = |aspect: f32| {
        let model = GuideModel {
            window_title: "test.md".to_owned(),
            show_sidebar: Some(false),
            char_aspect: aspect,
            tabs: vec![GuideTabItem {
                id: sections[0].id.clone(),
                title: sections[0].title.clone(),
                active: true,
                match_count: None,
            }],
            active_title: "Links".to_owned(),
            active_index: 0,
            section_count: 1,
            lines: lines.clone(),
            ..GuideModel::default()
        };
        let dl = build_guide(&model, GUIDE_DEFAULT_SIZE, &theme);
        validate_draw_list(&dl).expect("valid draw list");
        (model, dl)
    };

    let (_, dl_wide) = build_with_aspect(0.60);
    let (model_narrow, dl_narrow) = build_with_aspect(0.48);

    let hb_of = |dl: &UiDrawList, id: &str| -> [f32; 4] {
        dl.hit_boxes
            .iter()
            .find(|h| h.id == id)
            .unwrap_or_else(|| panic!("missing {id}"))
            .rect
    };
    let small_px = (theme.font_px - 1.5).clamp(8.5, 15.0);
    let tiny_px = (theme.font_px - 2.5).clamp(8.0, 14.0);
    let rendered = guide_rendered_links(&model_narrow, GUIDE_DEFAULT_SIZE);
    assert_eq!(rendered.len(), 4);

    let base_x = CONTENT_PAD;
    let expected_specs: [(f32, f32); 4] = [
        (base_x, small_px),        // "Guide" on paragraph
        (base_x, small_px),        // "https://example.org/docs" (2nd link on same line)
        (base_x + 18.0, small_px), // "Rust" on bullet (+18px)
        (base_x + 10.0, tiny_px),  // "crates/glyph-ui/src/links.rs" in code (+10px)
    ];
    for (idx, &(text_x, px)) in expected_specs.iter().enumerate() {
        let id = format!("guide:link:{idx}");
        let span = &rendered[idx].span;
        let chars = (span.char_end - span.char_start) as f32;
        let hb_n = hb_of(&dl_narrow, &id);
        let hb_w = hb_of(&dl_wide, &id);

        let exp_x_n = text_x + span.char_start as f32 * (px * 0.48);
        let exp_w_n = chars * (px * 0.48);
        assert!(
            (hb_n[0] - exp_x_n).abs() < 0.01 && (hb_n[2] - exp_w_n).abs() < 0.01,
            "link {idx} narrow mismatch: got {hb_n:?}, expected x={exp_x_n}, w={exp_w_n}"
        );
        assert!(
            hb_n[2] < hb_w[2] - 1.0,
            "narrow aspect must produce narrower hit-box than wide aspect for link {idx}"
        );
        assert!(
            dl_narrow
                .rects
                .iter()
                .chain(dl_narrow.clips.iter().flat_map(|c| c.rects.iter()))
                .any(|r| {
                    (r.rect[0] - hb_n[0]).abs() < 0.01
                        && (r.rect[2] - hb_n[2]).abs() < 0.01
                        && (r.rect[3] - 1.0).abs() < 0.01
                }),
            "missing aligned underline rect for {id}"
        );
    }

    for bad in [0.0, -0.5, f32::NAN, f32::INFINITY, 10.0] {
        let (m, dl) = build_with_aspect(bad);
        assert_eq!(m.effective_char_aspect(), DEFAULT_CHAR_ASPECT);
        assert_eq!(hb_of(&dl, "guide:link:0"), hb_of(&dl_wide, "guide:link:0"));
    }
}

#[test]
fn emoji_and_cjk_links_align_underlines_and_hit_boxes_by_display_columns() {
    let theme = ThemeTokens::dark();
    // "👨‍👩‍👧 " = 3 display cols (6 scalars); "漢語" = 4 display cols (2 scalars);
    // " é " = 3 display cols (4 scalars); "Docs" = 4 display cols.
    let md =
        "## Unicode\n\n👨‍👩‍👧 [漢語](https://example.org) e\u{0301} [Docs](https://example.org/d)\n";
    let w = guide_content_width_px_for(GUIDE_DEFAULT_SIZE, false);
    let (sections, lines) = layout_document(DocumentMode::Markdown, "u.md", md, w, theme.font_px);
    let model = GuideModel {
        window_title: "u.md".to_owned(),
        show_sidebar: Some(false),
        char_aspect: 0.5,
        tabs: vec![GuideTabItem {
            id: sections[0].id.clone(),
            title: sections[0].title.clone(),
            active: true,
            match_count: None,
        }],
        active_title: "Unicode".to_owned(),
        active_index: 0,
        section_count: 1,
        lines,
        ..GuideModel::default()
    };
    let dl = build_guide(&model, GUIDE_DEFAULT_SIZE, &theme);
    let small_px = (theme.font_px - 1.5).clamp(8.5, 15.0);
    let adv = small_px * 0.5;
    let hb0 = dl
        .hit_boxes
        .iter()
        .find(|h| h.id == "guide:link:0")
        .unwrap()
        .rect;
    let hb1 = dl
        .hit_boxes
        .iter()
        .find(|h| h.id == "guide:link:1")
        .unwrap()
        .rect;
    assert!((hb0[0] - (CONTENT_PAD + 3.0 * adv)).abs() < 0.01);
    assert!((hb0[2] - 4.0 * adv).abs() < 0.01);
    // Preceding "👨‍👩‍👧 漢語 é " = 2 + 1 + 4 + 1 + 1 + 1 = 10 display cols.
    assert!((hb1[0] - (CONTENT_PAD + 10.0 * adv)).abs() < 0.01);
    assert!((hb1[2] - 4.0 * adv).abs() < 0.01);
}

#[test]
fn real_stage_guide_parses_and_validates_every_section() {
    let md = include_str!("../../../../docs/stage-guide.md");
    let sections = parse_guide_markdown(md);
    assert_eq!(sections.len(), 12);
    let theme = ThemeTokens::dark();
    let content_w = guide_content_width_px(GUIDE_DEFAULT_SIZE);

    for (idx, sec) in sections.iter().enumerate() {
        let lines = layout_guide_section(sec, content_w, theme.font_px);
        assert!(
            !lines.is_empty(),
            "section {} ({}) laid out empty",
            sec.id,
            sec.title
        );
        for line in &lines {
            assert!(
                !line.text.contains("<!-- BEGIN:") && !line.text.contains("<!-- END:"),
                "marker leaked into section {}: {:?}",
                sec.id,
                line.text
            );
        }
        let tabs = sections
            .iter()
            .enumerate()
            .map(|(i, s)| GuideTabItem {
                id: s.id.clone(),
                title: s.title.clone(),
                active: i == idx,
                match_count: None,
            })
            .collect();
        let model = GuideModel {
            tabs,
            active_title: sec.title.clone(),
            active_index: idx,
            section_count: sections.len(),
            lines,
            ..GuideModel::default()
        };
        for size in [
            GUIDE_DEFAULT_SIZE,
            (520.0, 380.0),
            (140.0, 140.0),
            (60.0, 60.0),
            (0.0, 0.0),
            (f32::NAN, f32::INFINITY),
        ] {
            let dl = build_guide(&model, size, &theme);
            validate_draw_list(&dl)
                .unwrap_or_else(|e| panic!("invalid draw list for {} at {size:?}: {e}", sec.id));
        }
    }
}

#[test]
fn guide_and_viewer_content_scale_cleanly_across_10px_13px_24px_and_36px() {
    let theme = ThemeTokens::dark();
    assert_eq!(guide_line_height(13.0), 20.0);
    assert_eq!(guide_source_gutter_width(13.0), 46.0);
    assert_eq!(
        guide_visible_lines(GUIDE_DEFAULT_SIZE),
        guide_visible_lines_for(GUIDE_DEFAULT_SIZE, 13.0)
    );

    let md = "## Zoom Check\n\n\
              A long paragraph with [Stage Docs](https://example.org/stage) that should wrap \
              narrower and render with larger font_px and taller non-overlapping rows as the \
              content font size increases.\n\n\
              - Bullet item with detail\n\n\
              ```\n\
              let x = 42;\n\
              ```\n";
    let src: String = (1..=60)
        .map(|i| format!("let line_{i:04} = \"value_{i}_with_padding_for_wrap\";\n"))
        .collect();

    let sizes = [10.0_f32, 13.0, 24.0, 36.0];
    let mut prev_line_h = 0.0_f32;
    let mut prev_gutter = 0.0_f32;
    let mut prev_visible = usize::MAX;
    let mut prev_link_w = 0.0_f32;
    let mut prev_md_max_font = 0.0_f32;

    for &px in &sizes {
        let line_h = guide_line_height(px);
        let gutter = guide_source_gutter_width(px);
        let visible = guide_visible_lines_for(GUIDE_DEFAULT_SIZE, px);
        assert!(
            line_h > prev_line_h,
            "line_h must grow with font_px: {px} -> {line_h} vs {prev_line_h}"
        );
        assert!(
            gutter >= prev_gutter,
            "gutter must not shrink: {px} -> {gutter} vs {prev_gutter}"
        );
        assert!(
            visible < prev_visible,
            "visible lines must shrink at larger font_px: {px} -> {visible} vs {prev_visible}"
        );
        prev_line_h = line_h;
        prev_gutter = gutter;
        prev_visible = visible;

        // Markdown mode
        let w_md = guide_content_width_px_for(GUIDE_DEFAULT_SIZE, false);
        let sections = parse_guide_markdown(md);
        let md_lines = layout_guide_section_with_aspect(&sections[0], w_md, px, 0.54);
        let md_model = GuideModel {
            window_title: "zoom.md".to_owned(),
            show_sidebar: Some(false),
            char_aspect: 0.54,
            content_font_px: Some(px),
            tabs: vec![GuideTabItem {
                id: sections[0].id.clone(),
                title: sections[0].title.clone(),
                active: true,
                match_count: None,
            }],
            active_title: "Zoom Check".to_owned(),
            active_index: 0,
            section_count: 1,
            lines: md_lines,
            ..GuideModel::default()
        };
        let dl_md = build_guide(&md_model, GUIDE_DEFAULT_SIZE, &theme);
        validate_draw_list(&dl_md).expect("valid scaled markdown draw list");
        let max_body_font = dl_md
            .clips
            .iter()
            .flat_map(|c| c.texts.iter())
            .map(|t| t.font_px)
            .fold(0.0_f32, f32::max);
        assert!(
            max_body_font > prev_md_max_font,
            "rendered content font_px must grow at {px}: got {max_body_font} vs {prev_md_max_font}"
        );
        prev_md_max_font = max_body_font;

        // Link hit-box width scales up monotonically with content font_px.
        let link_hb = dl_md
            .hit_boxes
            .iter()
            .find(|h| h.id == "guide:link:0")
            .expect("link:0 visible")
            .rect;
        assert!(
            link_hb[2] > prev_link_w,
            "link hit-box width must grow at {px}: {} vs {prev_link_w}",
            link_hb[2]
        );
        prev_link_w = link_hb[2];

        // Plain-text source mode with line numbers & gutter
        let src_lines = layout_plain_text_with_aspect(&src, w_md, px, 0.54);
        let src_model = GuideModel {
            window_title: "zoom.rs".to_owned(),
            show_sidebar: Some(false),
            focus_line: Some(3),
            char_aspect: 0.54,
            content_font_px: Some(px),
            tabs: vec![GuideTabItem {
                id: "zoom-rs".to_owned(),
                title: "zoom.rs".to_owned(),
                active: true,
                match_count: None,
            }],
            active_title: "zoom.rs".to_owned(),
            active_index: 0,
            section_count: 1,
            lines: src_lines,
            ..GuideModel::default()
        };
        let dl_src = build_guide(&src_model, GUIDE_DEFAULT_SIZE, &theme);
        validate_draw_list(&dl_src).expect("valid scaled plain-text draw list");
        // Adjacent rendered source lines must be separated vertically by >= font_px (no overlap).
        let mut body_ys: Vec<f32> = dl_src
            .clips
            .iter()
            .flat_map(|c| c.texts.iter())
            .filter(|t| t.text.starts_with("let line_"))
            .map(|t| t.pos[1])
            .collect();
        body_ys.sort_by(f32::total_cmp);
        assert!(
            body_ys.len() >= 2,
            "expected >= 2 source lines visible at {px}px"
        );
        for pair in body_ys.windows(2) {
            let dy = pair[1] - pair[0];
            assert!(
                dy >= line_h - 0.5,
                "source lines overlapped at {px}px: dy={dy}, line_h={line_h}"
            );
        }
    }
}

#[test]
fn guide_smooth_scroll_clips_body_and_overflowing_toc_sidebar_with_scrollbars() {
    let theme = ThemeTokens::dark();
    let size = (720.0, 380.0);
    let mut md = String::new();
    for s in 1..=22 {
        md.push_str(&format!("## Section {s:02}\n\n"));
        if s == 1 {
            for l in 1..=45 {
                md.push_str(&format!(
                    "- Line {l:02} with [link {l}](https://example.org/{l}) in body.\n"
                ));
            }
        } else {
            md.push_str(&format!("Details for section {s}.\n\n"));
        }
    }
    let sections = parse_guide_markdown(&md);
    assert_eq!(sections.len(), 22);
    let content_w = guide_content_width_px_for(size, true);
    let lines = layout_guide_section(&sections[0], content_w, theme.font_px);
    let tabs: Vec<GuideTabItem> = sections
        .iter()
        .enumerate()
        .map(|(i, s)| GuideTabItem {
            id: s.id.clone(),
            title: s.title.clone(),
            active: i == 0,
            match_count: None,
        })
        .collect();
    let mut model = GuideModel {
        tabs,
        active_title: sections[0].title.clone(),
        active_index: 0,
        section_count: sections.len(),
        lines,
        scroll_px: 37.5,
        sidebar_scroll_px: 52.5,
        ..GuideModel::default()
    };
    let metrics = guide_layout_metrics(&model, size, &theme);
    assert!(metrics.body_max_scroll_px > 100.0);
    assert!(metrics.sidebar_max_scroll_px > 100.0);

    let dl = build_guide(&model, size, &theme);
    validate_draw_list(&dl).expect("mid-scroll guide draw list must validate");
    assert_eq!(
        dl.clips.len(),
        2,
        "expected independent clip regions for left TOC rail and document body"
    );
    // No legacy pagination arrow hit boxes or `1-N / M` range text.
    assert!(!dl
        .hit_boxes
        .iter()
        .any(|h| h.id == "guide:scroll_up" || h.id == "guide:scroll_down"));
    assert!(
        dl.texts
            .iter()
            .any(|t| t.text == format!("{} lines", model.lines.len())),
        "section header should show clean total line count"
    );

    // Every sidebar tab hit box stays strictly inside sidebar_viewport, and every body link
    // hit box stays strictly inside body_viewport.
    let sb = metrics.sidebar_viewport;
    let body = metrics.body_viewport;
    let tab_hits: Vec<_> = dl
        .hit_boxes
        .iter()
        .filter(|h| h.id.starts_with("guide:tab:"))
        .collect();
    assert!(!tab_hits.is_empty());
    assert!(
        !tab_hits.iter().any(|h| h.id == "guide:tab:section-01"),
        "tab 0 should scroll above top of sidebar at sidebar_scroll_px=52.5"
    );
    for hb in &tab_hits {
        assert!(hb.rect[1] >= sb[1] - 0.01 && hb.rect[1] + hb.rect[3] <= sb[1] + sb[3] + 0.01);
    }

    let link_hits: Vec<_> = dl
        .hit_boxes
        .iter()
        .filter(|h| h.id.starts_with("guide:link:"))
        .collect();
    assert!(!link_hits.is_empty());
    let rendered_links = guide_rendered_links(&model, size);
    for hb in &link_hits {
        assert!(
            hb.rect[1] >= body[1] - 0.01 && hb.rect[1] + hb.rect[3] <= body[1] + body[3] + 0.01
        );
        let idx = parse_guide_link_hit(&hb.id).expect("valid link idx");
        assert_eq!(
            guide_link_at(&model, size, idx),
            rendered_links.get(idx).map(|r| r.span.clone()),
            "guide_link_at must match rendered link index mid-pixel-scroll"
        );
    }

    // Scroll to the bottom of both body and TOC rail: last tab & last line become visible.
    model.scroll_px = metrics.body_max_scroll_px;
    model.sidebar_scroll_px = metrics.sidebar_max_scroll_px;
    let dl_end = build_guide(&model, size, &theme);
    validate_draw_list(&dl_end).expect("bottom-scrolled guide draw list must validate");
    assert!(dl_end
        .hit_boxes
        .iter()
        .any(|h| h.id == "guide:tab:section-22"));
}
